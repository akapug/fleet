package byname

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func byNameRepo(t *testing.T) string {
	return committedRepo(t, map[string]string{
		"rust/Cargo.toml":              "[workspace]\nmembers = [\"crates/a\"]\n",
		"rust/crates/a/Cargo.toml":     "[package]\nname = \"a\"\nautotests = false\n\n[[test]]\nname = \"suite\"\npath = \"tests/suite.rs\"\n\n[[test]]\nname = \"alone\"\npath = \"tests/alone.rs\"\n",
		"rust/crates/a/src/lib.rs":     "#[cfg(test)]\nmod tests {\n    #[test]\n    fn inline_one() {}\n}\nfn helper() {}\n",
		"rust/crates/a/tests/suite.rs": "mod duty2_seat_mood;\nmod one_copy;\nmod truthy_one_copy;\nmod settings_web_parity;\nmod repeat_web;\n#[path = \"x-2-y.rs\"]\nmod x_2_y;\n",
		"rust/crates/p/Cargo.toml":                        "[package]\nname = \"p\"\nautotests = false\n\n[[test]]\nname = \"server\"\npath = \"tests/server.rs\"\n\n[[test]]\nname = \"server_env\"\npath = \"tests/server_env.rs\"\n\n[[test]]\nname = \"suite_b\"\npath = \"tests/suite_b.rs\"\n",
		"rust/crates/p/src/lib.rs":                        "#[path = \"../tests/in_the_library.rs\"]\nmod in_the_library;\n",
		"rust/crates/p/tests/in_the_library.rs":           "#[test]\nfn runs_in_lib() {}\n",
		"rust/crates/p/tests/server.rs":                   "mod shared;\n",
		"rust/crates/p/tests/server_env.rs":               "#[path = \"health_real_metrics_test.rs\"]\nmod health_real_metrics_test;\n",
		"rust/crates/p/tests/health_real_metrics_test.rs": "#[test]\nfn lists_the_registry() {}\n",
		"rust/crates/p/tests/suite_b.rs":                  "mod local_parity;\n#[path = \"shared.rs\"]\nmod shared;\n",
		"rust/crates/p/tests/local_parity.rs":             "mod deeper;\n",
		"rust/crates/p/tests/local_parity/deeper.rs":      "#[test]\nfn goes_two_down() {}\n",
		"rust/crates/p/tests/shared.rs":                   "#[test]\nfn mounted_twice() {}\n",
		"rust/crates/p/tests/orphan.rs":                   "#[test]\nfn nobody_mounts_this() {}\n",
		"rust/crates/a/tests/alone.rs":                    "#[test]\nfn stands_alone() {}\n",
		"rust/crates/a/tests/duty2_seat_mood.rs":          "// a module of the suite\n",
		"rust/crates/a/tests/one_copy.rs":                 "// a module of the suite\n",
		"rust/crates/a/tests/truthy_one_copy.rs":          "// its name ends like one_copy's\n",
		"rust/crates/a/tests/settings_web_parity.rs":      "// a module of the suite\n",
		"rust/crates/a/tests/repeat_web.rs":               "#[tokio::test(flavor = \"multi_thread\")]\n#[ignore]\nasync fn a_row_is_refused() {}\n",
		"rust/crates/a/tests/x-2-y.rs":                    "#[test]\nfn hyphen_digit_file_runs() {}\n",
		"rust/crates/a/src/duty/rest_end_tests.rs": "#[test]\nfn rest_end_reads_the_pane() {}\n#[test]\nfn rest_end_types_the_wake() {}\n",
		"rust/crates/a/src/modes.rs": "pub fn modes() {}\n#[cfg(test)]\nmod refill_tests {\n    #[test]\n    fn refill_replays_the_burn() {}\n}\n",
		"ledger/test_ledger.py":      "import unittest\n\nclass TestRows(unittest.TestCase):\n    def test_a_row_holds(self):\n        pass\n\nif __name__ == \"__main__\":\n    unittest.main()\n",
		"deploy/test-net-probe.py": "import unittest\n\nclass Heat(unittest.TestCase):\n    def test_a_wrong_clock(self):\n        pass\n\nif __name__ == \"__main__\":\n    unittest.main()\n",
		"ledger/test-x-y.py":       "import unittest\n\nclass Cold(unittest.TestCase):\n    def test_a_bare_one(self):\n        pass\n",
		"ledger/keep_out.py":       "import unittest\n\nclass Kept(unittest.TestCase):\n    def test_a_plain_one(self):\n        pass\n",
		"checks/go.mod":            "module checks\n\ngo 1.22\n",
		"checks/rows_test.go":      "package checks\n\nimport \"testing\"\n\nfunc TestLedgerRows(t *testing.T) {}\n",
		"scripts/land-door-test":   "#!/bin/sh\necho ok\n",
	})
}

// committedRepo writes files, commits them and -> the repo: byNameRepo's corpus and a case's own files.
func committedRepo(t *testing.T, files map[string]string) string {
	t.Helper()
	repo := t.TempDir()
	for name, body := range files {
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
	const p = "cargo test --manifest-path rust/crates/p/Cargo.toml "
	for _, tc := range []struct{ word, prefix, want string }{
		{"a_row_is_refused", "", a + "--test suite -- a_row_is_refused"},
		{"repeat_web", "ledger/", a + "--test suite -- repeat_web::"},
		{"repeat_web::", "", a + "--test suite -- repeat_web::"},
		{"tests/repeat_web.rs::a_row_is_refused", "rust/crates/a/", a + "--test suite -- a_row_is_refused"},
		{"duty2_seat_mood", "", a + "--test suite -- duty2_seat_mood::"},
		{"one_copy", "", a + "--test suite -- one_copy::"},
		{"settings_web_parity", "", a + "--test suite -- settings_web_parity::"},
		{"stands_alone", "", a + "--test alone -- stands_alone"},
		{"lists_the_registry", "", p + "--test server_env -- lists_the_registry"},
		{"local_parity", "", p + "--test suite_b -- local_parity::"},
		{"runs_in_lib", "", p + "--lib -- runs_in_lib"},
		{"goes_two_down", "", p + "--test suite_b -- goes_two_down"},
		{"deeper.rs", "", p + "--test suite_b -- local_parity::deeper::"},
		{"mounted_twice", "", p + "--test server --test suite_b -- mounted_twice"},
		{"inline_one", "", a + "--lib -- inline_one"},
		{"tests::inline_one", "", a + "--lib -- inline_one"},
		{"test_a_row_holds", "", "cd ledger && python3 -B test_ledger.py TestRows.test_a_row_holds"},
		{"ledger.test_ledger.TestRows.test_a_row_holds", "", "cd ledger && python3 -B test_ledger.py TestRows.test_a_row_holds"},
		{"TestRows", "", "cd ledger && python3 -B test_ledger.py TestRows"},
		{"test_ledger.py", "ledger/", "cd ledger && python3 -B test_ledger.py"},
		{"Heat.test_a_wrong_clock", "", "cd deploy && python3 -B test-net-probe.py Heat.test_a_wrong_clock"},
		{"Cold.test_a_bare_one", "", "cd ledger && python3 -B -m unittest test-x-y.Cold.test_a_bare_one"},
		{"test-net-probe.py", "deploy/", "cd deploy && python3 -B test-net-probe.py"},
		{"TestLedgerRows", "", "cd checks && go test -count=1 -v -run ^(TestLedgerRows)$ ./"},
		{"land-door-test", "rust/", "./scripts/land-door-test"},
		{"a_row", "", a + "--test suite -- a_row"},
		{"hyphen_digit_file_runs", "", a + "--test suite -- hyphen_digit_file_runs"},
		{"hyphen_digit_file", "", a + "--test suite -- hyphen_digit_file"},
		{"rust/crates/a/src/duty/rest_end_tests.rs", "", a + "--lib -- duty::rest_end_tests::"},
		{"rest_end_tests::", "", a + "--lib -- duty::rest_end_tests::"},
		{"duty::rest_end_tests::", "", a + "--lib -- duty::rest_end_tests::"},
		{"TestLedger", "", "cd checks && go test -count=1 -v -run ^TestLedger ./"},
		{"refill_tests::", "", a + "--lib -- refill_tests::"},
	} {
		_, lines, err := Command(repo, "HEAD", tc.prefix, []string{tc.word})
		if err != nil || strings.Join(lines, "; ") != tc.want {
			t.Errorf("%s: got %q %v, want %q", tc.word, lines, err, tc.want)
		}
	}
}

func TestByNameMisspelledSendsNoJobAndListsTheNearest(t *testing.T) {
	repo := byNameRepo(t)
	for word, near := range map[string]string{"a_row_is_refuse": "a_row_is_refused", "repeat_wbe": "repeat_web", "helper": "no job was sent"} {
		command, _, err := Command(repo, "HEAD", "", []string{word})
		if command != nil || err == nil || !strings.Contains(err.Error(), near) {
			t.Errorf("%s: %v %v, want a refusal naming %s", word, command, err, near)
		}
	}
}

// A file no target mounts would run 0 tests or no target at all: no job, and the full form is named.
func TestByNameAFileNoTargetMountsSendsNoJob(t *testing.T) {
	command, _, err := Command(byNameRepo(t), "HEAD", "", []string{"nobody_mounts_this"})
	if command != nil || err == nil || !strings.Contains(err.Error(), "rust/crates/p/tests/orphan.rs") || !strings.Contains(err.Error(), "fab test -- cargo test") {
		t.Errorf("%v %v, want a refusal naming the file and the full form", command, err)
	}
}

func TestByNameLeavesOutOfAPlaceThatHoldsNoTest(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"rust/crates/a/Cargo.toml":          "[package]\nname = \"a\"\nautotests = false\n\n[[test]]\nname = \"suite\"\npath = \"tests/suite.rs\"\n",
		"rust/crates/a/src/lib.rs":          "pub mod work_kinds;\n",
		"rust/crates/a/tests/suite.rs":      "mod work_kinds;\n",
		"rust/crates/a/tests/work_kinds.rs": "#[test]\nfn a_row_is_read() {}\n",
		"rust/crates/a/src/work_kinds.rs":   "// a source file of the same name\npub fn rows() {}\n",
		"rust/crates/b/Cargo.toml":         "[package]\nname = \"b\"\n",
		"rust/crates/b/src/lib.rs":         "pub mod duty;\n",
		"rust/crates/b/src/duty.rs":        "mod tests;\npub fn serve() {}\n",
		"rust/crates/b/src/duty/tests.rs":  "#[test]\nfn a_hook_is_served() {}\n",
		"rust/crates/b/tests/duty.rs":      "#[test]\nfn a_duty_row_is_settled() {}\n",
		"rust/crates/b/src/other/tests.rs": "// no file called other.rs declares this\n",
	})
	command, said, err := Command(repo, "HEAD", "", []string{"work_kinds.rs"})
	if err != nil {
		t.Fatal(err)
	}
	const want = "cargo test --manifest-path rust/crates/a/Cargo.toml --test suite -- work_kinds::"
	if len(said) == 0 || said[0] != want {
		t.Errorf("said %q, want the one place that holds tests: %q", said, want)
	}
	if !strings.Contains(strings.Join(said, "\n"), "rust/crates/a/src/work_kinds.rs") {
		t.Errorf("said %q, want one line naming the file left out", said)
	}
	command, said, err = Command(repo, "HEAD", "", []string{"duty.rs"})
	if err != nil {
		t.Fatal(err)
	}
	// duty.rs stands for a tests file and for src/duty.rs, which declares `mod tests;`: both places run.
	if !strings.Contains(strings.Join(command, " "), "rust/crates/b/Cargo.toml --lib") {
		t.Errorf("ran %q, want the lib of a file that declares its tests beside the tests file", command[2])
	}
}

func TestByNameModuleWordNamesEachPlace(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"rust/Cargo.toml":                                 "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
		"rust/crates/a/Cargo.toml":                        "[package]\nname = \"a\"\n",
		"rust/crates/a/src/lib.rs":                        "",
		"rust/crates/a/src/duty/rest_end_tests.rs":        "#[test]\nfn a_place() {}\n",
		"rust/crates/b/Cargo.toml":                        "[package]\nname = \"b\"\n",
		"rust/crates/b/src/lib.rs":                        "",
		"rust/crates/b/src/duty/rest_end_tests.rs":        "#[test]\nfn b_place() {}\n",
		"rust/crates/b/src/other/rest_end_tests.rs":       "#[test]\nfn not_this_place() {}\n",
		"rust/crates/b/src/duty/rest_end_tests/mod.rs":    "mod deeper;\n",
		"rust/crates/b/src/duty/rest_end_tests/deeper.rs": "#[test]\nfn under_the_folder() {}\n",
	})
	_, said, err := Command(repo, "HEAD", "", []string{"duty::rest_end_tests::"})
	if err != nil {
		t.Fatal(err)
	}
	joined := strings.Join(said, "\n")
	for _, want := range []string{
		"cargo test --manifest-path rust/crates/a/Cargo.toml --lib -- duty::rest_end_tests::",
		"cargo test --manifest-path rust/crates/b/Cargo.toml --lib -- duty::rest_end_tests::",
	} {
		if !strings.Contains(joined, want) {
			t.Errorf("said %q, want a place running %s", said, want)
		}
	}
	if strings.Contains(joined, "other::") {
		t.Errorf("said %q, want no place whose path duty:: does not fit", said)
	}
	// The bare word fits every place the stem names, the FOLDER/mod.rs one included through its folder's tests.
	_, said, err = Command(repo, "HEAD", "", []string{"rest_end_tests::"})
	if err != nil {
		t.Fatal(err)
	}
	if got := strings.Count(strings.Join(said, "\n"), "rest_end_tests"); got < 3 {
		t.Errorf("said %q, want every place the stem names", said)
	}
}

func TestByNameBlockWithNoTestIsNotAPlace(t *testing.T) {
	// Two files hold `mod common {` and no test: today they are two places that run 0 tests, after none.
	noTest := committedRepo(t, map[string]string{
		"rust/Cargo.toml":          "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
		"rust/crates/a/Cargo.toml": "[package]\nname = \"a\"\nautotests = false\n",
		"rust/crates/a/src/lib.rs": "",
		"rust/crates/a/src/one.rs": "#[cfg(test)]\nmod common {}\n",
		"rust/crates/b/Cargo.toml": "[package]\nname = \"b\"\nautotests = false\n",
		"rust/crates/b/src/lib.rs": "",
		"rust/crates/b/src/two.rs": "#[cfg(test)]\nmod common {}\n",
	})
	if command, _, err := Command(noTest, "HEAD", "", []string{"common::"}); err == nil {
		t.Errorf("sent %q, want a refusal: no block of common:: holds a test", command)
	}
	// A third file holds `mod common {` with a test in it: that one alone runs.
	withTest := committedRepo(t, map[string]string{
		"rust/Cargo.toml":            "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
		"rust/crates/a/Cargo.toml":   "[package]\nname = \"a\"\nautotests = false\n",
		"rust/crates/a/src/lib.rs":   "",
		"rust/crates/a/src/one.rs":   "#[cfg(test)]\nmod common {}\n",
		"rust/crates/b/Cargo.toml":   "[package]\nname = \"b\"\nautotests = false\n",
		"rust/crates/b/src/lib.rs":   "",
		"rust/crates/b/src/three.rs": "#[cfg(test)]\nmod common {\n    #[test]\n    fn a_common_runs() {}\n}\n",
	})
	_, said, err := Command(withTest, "HEAD", "", []string{"common::"})
	if err != nil {
		t.Fatal(err)
	}
	const want = "cargo test --manifest-path rust/crates/b/Cargo.toml --lib -- common::"
	if len(said) != 1 || said[0] != want {
		t.Errorf("said %q, want the one place that holds a test: %q", said, want)
	}
}

func TestByNameModuleBlockInsideSrcIsFound(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"rust/Cargo.toml":              "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
		"rust/crates/a/Cargo.toml":     "[package]\nname = \"a\"\nautotests = false\n",
		"rust/crates/a/src/lib.rs":     "",
		"rust/crates/a/src/modes.rs":   "#[cfg(test)]\nmod refill_tests {\n    #[test]\n    fn refill_a_replays_the_burn() {}\n}\n",
		"rust/crates/b/Cargo.toml":     "[package]\nname = \"b\"\nautotests = false\n",
		"rust/crates/b/src/lib.rs":     "",
		"rust/crates/b/src/planner.rs": "#[cfg(test)]\nmod refill_tests {\n    #[test]\n    fn refill_b_replays_the_burn() {}\n}\n",
	})
	_, said, err := Command(repo, "HEAD", "", []string{"refill_tests::"})
	if err != nil {
		t.Fatal(err)
	}
	joined := strings.Join(said, "\n")
	for _, want := range []string{
		"cargo test --manifest-path rust/crates/a/Cargo.toml --lib -- refill_tests::",
		"cargo test --manifest-path rust/crates/b/Cargo.toml --lib -- refill_tests::",
	} {
		if !strings.Contains(joined, want) {
			t.Errorf("said %q, want a place running %s", said, want)
		}
	}
	// A name no block holds is still the refusal of today.
	if _, _, err := Command(repo, "HEAD", "", []string{"no_such_tests::"}); err == nil {
		t.Errorf("accepted a name no mod block holds")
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
		err := exec.Command("bash", "-c", jobScript(tc.runs, false)).Run()
		got := 0
		if exit, ok := err.(*exec.ExitError); ok {
			got = exit.ExitCode()
		}
		if got != tc.want {
			t.Errorf("%s: exit %d, want %d", name, got, tc.want)
		}
	}
}

func TestByNameVitestFileRuns(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"package.json":                         `{"name":"root","devDependencies":{"typescript":"5"}}`,
		"pnpm-lock.yaml":                       "lockfileVersion: '9.0'\n",
		"apps/web/package.json":                `{"name":"@g/web","devDependencies":{"vitest":"3"}}`,
		"apps/web/src/lib/app-results.test.ts": "import { test, expect } from 'vitest'\ntest('a row holds', () => { expect(1).toBe(1) })\n",
		"apps/api/package.json":                `{"name":"@g/api","devDependencies":{"vitest":"3"}}`,
		"apps/api/src/rows.test.ts":            "import { test, expect } from 'vitest'\ntest('a row holds', () => { expect(1).toBe(1) })\n",
		"packages/db/package.json":             `{"name":"@g/db","devDependencies":{"drizzle-orm":"0.3"}}`,
		"packages/db/schema.test.ts":           "import { test, expect } from 'vitest'\ntest('a row holds', () => { expect(1).toBe(1) })\n",
	})
	for _, tc := range []struct{ word, prefix, want string }{
		{"apps/web/src/lib/app-results.test.ts", "", "cd apps/web && npx vitest run src/lib/app-results.test.ts"},
		{"app-results.test.ts", "apps/web/src/lib/", "cd apps/web && npx vitest run src/lib/app-results.test.ts"},
		{"apps/api/src/rows.test.ts", "", "cd apps/api && npx vitest run src/rows.test.ts"},
		{"apps/web/package.json", "", "fab test: apps/web/package.json: this file is there"},
	} {
		_, lines, err := Command(repo, "HEAD", tc.prefix, []string{tc.word})
		if strings.HasPrefix(tc.want, "fab test: ") {
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Errorf("%s: %v, want a refusal naming the file", tc.word, err)
			}
			continue
		}
		if err != nil || strings.Join(lines, "; ") != tc.want {
			t.Errorf("%s: got %q %v, want %q", tc.word, lines, err, tc.want)
		}
	}
}

func TestByNameNoVitestSaysTheNewWords(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"package.json":               `{"name":"root"}`,
		"packages/db/package.json":   `{"name":"@g/db","devDependencies":{"drizzle-orm":"0.3"}}`,
		"packages/db/schema.test.ts": "import { test, expect } from 'vitest'\n",
	})
	_, _, err := Command(repo, "HEAD", "", []string{"packages/db/schema.test.ts"})
	if err == nil || !strings.Contains(err.Error(), "fab test runs it only with vitest") || !strings.Contains(err.Error(), "fab test -- COMMAND") {
		t.Errorf("%v, want the vitest words and the -- form", err)
	}
}

func TestByNameTwoFilesOfOneFolderAreOneRun(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"package.json":                `{"name":"root"}`,
		"apps/web/package.json":       `{"name":"@g/web","devDependencies":{"vitest":"3"}}`,
		"apps/web/src/lib/a.test.ts":  "import { test } from 'vitest'\n",
		"apps/web/src/lib/b.test.ts":  "import { test } from 'vitest'\n",
		"apps/web/src/lib/b.spec.ts":  "import { test } from 'vitest'\n",
		"apps/web/src/lib/c.test.tsx": "import { test } from 'vitest'\n",
	})
	_, lines, err := Command(repo, "HEAD", "", []string{"apps/web/src/lib/a.test.ts", "apps/web/src/lib/b.test.ts", "apps/web/src/lib/b.spec.ts", "apps/web/src/lib/c.test.tsx"})
	if err != nil {
		t.Fatal(err)
	}
	want := "cd apps/web && npx vitest run src/lib/a.test.ts src/lib/b.test.ts src/lib/b.spec.ts src/lib/c.test.tsx"
	if strings.Join(lines, "; ") != want {
		t.Errorf("got %q, want %q", lines, want)
	}
	// The job script judges every word against the one run: each of the four words is a group of the run.
	script := jobScript([]testRun{{count: "js", label: "apps/web/src/lib/a.test.ts", dir: "apps/web",
		more: []string{"apps/web/src/lib/b.test.ts", "apps/web/src/lib/b.spec.ts", "apps/web/src/lib/c.test.tsx"},
		argv: []string{"npx", "vitest", "run", "src/lib/a.test.ts", "src/lib/b.test.ts"}}}, false)
	for _, word := range []string{"a.test.ts", "b.test.ts", "b.spec.ts", "c.test.tsx"} {
		if !strings.Contains(script, "group apps/web/src/lib/"+word+" 0") {
			t.Errorf("script %q has no group of the run for %s", script, word)
		}
	}
}

func TestByNameFileNotThereKeepsOldWords(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"package.json":               `{"name":"root"}`,
		"apps/web/package.json":      `{"name":"@g/web","devDependencies":{"vitest":"3"}}`,
		"apps/web/src/lib/a.test.ts": "import { test } from 'vitest'\n",
	})
	_, _, err := Command(repo, "HEAD", "", []string{"apps/web/src/lib/gone.test.ts"})
	if err == nil || !strings.Contains(err.Error(), "no test or test file is called") {
		t.Errorf("%v, want the old refusal", err)
	}
}

func TestByNameProjectSettingRunsItsOwnFile(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"Gemfile":                 "source 'https://rubygems.org'\n",
		"spec/requests/a_spec.rb": "RSpec.describe do\nend\n",
		"spec/requests/b_spec.rb": "RSpec.describe do\nend\n",
		"spec/requests/c_spec.rb": "RSpec.describe do\nend\n",
	})
	// The setting names how ONE spec file of this project is run: `sh -c` with {files} the asked files, {sha} the commit.
	words := []string{"_spec.rb=sh -c 'echo gate {files} at {sha}'"}
	command, lines, err := CommandBy(repo, "HEAD", "", []string{"spec/requests/a_spec.rb", "spec/requests/b_spec.rb"}, words)
	if err != nil {
		t.Fatal(err)
	}
	// One start, run by the project's own command: both files stand in it, {files} and {sha} filled.
	if len(lines) != 1 || !strings.Contains(lines[0], "spec/requests/a_spec.rb") || !strings.Contains(lines[0], "spec/requests/b_spec.rb") {
		t.Errorf("said %q, want one line naming both files", lines)
	}
	if len(command) != 3 || command[0] != "bash" || command[1] != "-c" {
		t.Fatalf("command %q, want bash -c SCRIPT", command)
	}
	script := command[2]
	for _, want := range []string{"echo gate", "spec/requests/a_spec.rb", "spec/requests/b_spec.rb"} {
		if !strings.Contains(script, want) {
			t.Errorf("script %q has no %q", script, want)
		}
	}
	// {sha} stands for the commit this job ships, quoted.
	if !strings.Contains(script, Quote("HEAD")) {
		t.Errorf("script %q has no {sha} (%s)", script, Quote("HEAD"))
	}
	// The said line is what runs: every word quoted as runLine quotes it, so copying the line runs the script.
	inner := "sh -c 'echo gate " + Quote("spec/requests/a_spec.rb") + " " + Quote("spec/requests/b_spec.rb") + " at " + Quote("HEAD") + "'"
	if want := runLine(testRun{dir: ".", argv: []string{"sh", "-c", inner}}); lines[0] != want {
		t.Errorf("said %q, want %q", lines[0], want)
	}
}

func TestByNameVitestWordInstallsAndCountsItsRun(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"package.json":   `{"name":"root","devDependencies":{"vitest":"3"}}`,
		"pnpm-lock.yaml": "lockfileVersion: '9.0'\n",
		"src/b.test.ts":  "import { test } from 'vitest'\n",
	})
	command, _, err := CommandBy(repo, "HEAD", "", []string{"src/b.test.ts"}, []string{".test.ts=vitest run {files}"})
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(command[2], "pnpm install --frozen-lockfile") {
		t.Errorf("the job installs nothing: %q", command[2])
	}
	// The neighbour that was right before: a word of another kind keeps the shell run, judged by its own exit status.
	other := committedRepo(t, map[string]string{
		"Gemfile":        "source 'https://rubygems.org'\n",
		"spec/a_spec.rb": "RSpec.describe do\nend\n",
	})
	command, _, err = CommandBy(other, "HEAD", "", []string{"spec/a_spec.rb"}, []string{"_spec.rb=bash scripts/gate.sh {sha} {files}"})
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(command[2], "scripts/gate.sh") || strings.Contains(command[2], "pnpm install") {
		t.Errorf("the other kind's start changed: %q", command[2])
	}
}

func TestByNameWordCoversEveryAskedWord(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"Gemfile":          "source 'https://rubygems.org'\n",
		"spec/a_spec.rb":   "RSpec.describe do\nend\n",
		"spec/b_spec.rb":   "RSpec.describe do\nend\n",
		"src/b.test.ts":    "import { test } from 'vitest'\n",
		"package.json":     `{"name":"root"}`,
		"src/package.json": `{"name":"src","devDependencies":{"vitest":"3"}}`,
	})
	// Two words: one start per kind, each with its own files only.
	command, lines, err := CommandBy(repo, "HEAD", "", []string{"spec/a_spec.rb", "src/b.test.ts"},
		[]string{"_spec.rb=bundle exec rspec {files}", ".test.ts=vitest run {files}"})
	if err != nil {
		t.Fatal(err)
	}
	if len(lines) != 2 {
		t.Fatalf("said %q, want one line per kind", lines)
	}
	if !strings.Contains(lines[0], "spec/a_spec.rb") || strings.Contains(lines[0], "b.test.ts") {
		t.Errorf("the ruby start %q names its own file only", lines[0])
	}
	if !strings.Contains(lines[1], "b.test.ts") || strings.Contains(lines[1], "a_spec.rb") {
		t.Errorf("the ts start %q names its own file only", lines[1])
	}
	// One word: the file of no ending is answered by the built-in guess beside the project's own start.
	_, lines, err = CommandBy(repo, "HEAD", "", []string{"spec/a_spec.rb", "src/b.test.ts"},
		[]string{"_spec.rb=bundle exec rspec {files}"})
	if err != nil {
		t.Fatal(err)
	}
	if len(lines) != 2 || !strings.Contains(lines[0], "spec/a_spec.rb") || !strings.Contains(lines[1], "b.test.ts") {
		t.Fatalf("said %q, want the project's start and the built-in guess's beside it", lines)
	}
	// A base name from the repo root stands for that tree file (named() reads one), so the setting stands before rubyRun.
	_, lines, err = CommandBy(repo, "HEAD", "", []string{"a_spec.rb", "b_spec.rb"},
		[]string{"_spec.rb=bash scripts/gate.sh {sha} {files}"})
	if err != nil {
		t.Fatal(err)
	}
	if len(lines) != 1 || !strings.Contains(lines[0], "scripts/gate.sh") || !strings.Contains(lines[0], "spec/b_spec.rb") {
		t.Fatalf("said %q, want the project's one start naming both base names", lines)
	}
	// Two words of ONE ending answer once: the file stands under the first, not under both.
	command, _, err = CommandBy(repo, "HEAD", "", []string{"spec/a_spec.rb"},
		[]string{"_spec.rb=bash scripts/gate.sh {files}", "_spec.rb=bash scripts/other.sh {files}"})
	if err != nil {
		t.Fatal(err)
	}
	if n := strings.Count(command[2], "scripts/gate.sh"); n != 1 {
		t.Fatalf("the file ran under %d commands, want 1: %q", n, command[2])
	}
	if strings.Contains(command[2], "scripts/other.sh") {
		t.Errorf("the second word of the same ending ran too: %q", command[2])
	}
}

// danger: refusal: `fab test spec/requests/new_member_spec.rb` said a file the tree HELD was not in it (job
// job_b4d3efacc667c1acb8e68859), so the job was never sent and the caller had no way on.
func TestByNameRubySpecRunsItsGemfileFolder(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"Gemfile":                     "source 'https://rubygems.org'\ngem 'rspec'\n",
		"spec/requests/new_member.rb": "RSpec.describe 'a member' do\nend\n",
		"spec/requests/x_spec.rb":     "RSpec.describe do\nend\n",
		"lib/rows_test.rb":            "require 'test_helper'\n",
		"notes.txt":                   "a file of no known kind\n",
		"api/Gemfile":                 "source 'https://rubygems.org'\n",
		"api/spec/inner_spec.rb":      "RSpec.describe do\nend\n",
	})
	for _, tc := range []struct{ word, prefix, want string }{
		{"spec/requests/x_spec.rb", "", "bundle exec rspec spec/requests/x_spec.rb"},
		{"x_spec.rb", "spec/requests/", "bundle exec rspec spec/requests/x_spec.rb"},
		{"api/spec/inner_spec.rb", "", "cd api && bundle exec rspec spec/inner_spec.rb"},
		{"lib/rows_test.rb", "", "bundle exec rspec lib/rows_test.rb"},
		{"notes.txt", "", "fab test: notes.txt: this file is there; fab test knows no program for it"},
		{"spec/requests/new_member.rb", "", "fab test: spec/requests/new_member.rb: this file is there"},
		// A name that is not in the tree says so as today.
		{"gone_spec.rb", "", "no test or test file is called gone_spec.rb"},
	} {
		_, lines, err := Command(repo, "HEAD", tc.prefix, []string{tc.word})
		if strings.HasPrefix(tc.want, "fab test: ") || strings.HasPrefix(tc.want, "no test or") {
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Errorf("%s: %v, want a refusal saying %s", tc.word, err, tc.want)
			}
			continue
		}
		if err != nil || strings.Join(lines, "; ") != tc.want {
			t.Errorf("%s: got %q %v, want %q", tc.word, lines, err, tc.want)
		}
	}
}

func TestByNameJobSumsThePlacesOfOneWord(t *testing.T) {
	place := func(file, result string) testRun {
		return testRun{label: "rules.rs", count: "rust", file: file, dir: ".",
			argv: []string{"sh", "-c", "echo 'test result: " + result + "'"}}
	}
	green := place("rust/crates/a/tests/rules.rs", "ok. 51 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out")
	empty := place("rust/crates/b/src/rules.rs", "ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out")
	for name, tc := range map[string]struct {
		runs    []testRun
		want    int
		note    string
		failure string
	}{
		"one place empty beside a green one": {[]testRun{green, empty}, 0,
			"rules.rs ran 0 tests in rust/crates/b/src/rules.rs, counted elsewhere", ""},
		"every place empty": {[]testRun{empty, place("rust/crates/c/src/rules.rs", "ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out")}, 3,
			"", "FAILED: rules.rs ran 0 tests"},
		"one place alone empty": {[]testRun{empty}, 3, "", "FAILED: rules.rs ran 0 tests"},
	} {
		out, err := exec.Command("bash", "-c", jobScript(tc.runs, false)).CombinedOutput()
		got := 0
		if exit, ok := err.(*exec.ExitError); ok {
			got = exit.ExitCode()
		}
		if got != tc.want {
			t.Errorf("%s: exit %d, want %d (%s)", name, got, tc.want, out)
		}
		if tc.note != "" && !strings.Contains(string(out), tc.note) {
			t.Errorf("%s: output %q, want the note %q", name, out, tc.note)
		}
		if tc.failure != "" && !strings.Contains(string(out), tc.failure) {
			t.Errorf("%s: output %q, want %q", name, out, tc.failure)
		}
	}
}

// fabd sizes a job by its script's first program: it must be the runner, after nothing but setup.
func TestByNameJobStartsWithTheRunner(t *testing.T) {
	script, _, err := Command(byNameRepo(t), "HEAD", "", []string{"a_row_is_refused"})
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.Split(script[2], "\n")
	if !strings.HasPrefix(lines[3], "cargo test --manifest-path rust/crates/a/Cargo.toml ") {
		t.Errorf("the fourth line is %q", lines[3])
	}
}

func TestByNameStartsNoMoreGitForMoreNames(t *testing.T) {
	repo := byNameRepo(t)
	var body strings.Builder
	var whole, part []string
	for i := range 20 {
		fmt.Fprintf(&body, "#[test]\nfn whole%02d_runs() {}\n#[test]\nfn part%02d_is_in_a_name() {}\n", i, i)
		whole = append(whole, fmt.Sprintf("whole%02d_runs", i))
		part = append(part, fmt.Sprintf("part%02d_is", i))
	}
	if err := os.WriteFile(filepath.Join(repo, "rust/crates/a/tests/alone.rs"), []byte(body.String()), 0o644); err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command("git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "many")
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("%v %s", err, out)
	}
	git, err := exec.LookPath("git")
	if err != nil {
		t.Fatal(err)
	}
	bin := t.TempDir()
	log := filepath.Join(bin, "starts")
	if err := os.WriteFile(filepath.Join(bin, "git"), []byte("#!/bin/sh\necho . >>"+Quote(log)+"\nexec "+Quote(git)+" \"$@\"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	starts := func(words []string) int {
		os.Remove(log)
		if _, lines, err := Command(repo, "HEAD", "", words); err != nil || len(lines) != len(words) {
			t.Fatalf("%d words: %d lines, %v", len(words), len(lines), err)
		}
		n, err := os.ReadFile(log)
		if err != nil {
			t.Fatal(err)
		}
		return strings.Count(string(n), "\n")
	}
	if two, forty := starts([]string{whole[0], part[0]}), starts(append(whole, part...)); two != forty {
		t.Errorf("git starts: %d for 2 names, %d for 40", two, forty)
	}
}

func TestByNameLeavesOutOfAVendoredFolder(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"rust/crates/a/Cargo.toml":     "[package]\nname = \"a\"\nautotests = false\n\n[[test]]\nname = \"suite\"\npath = \"tests/suite.rs\"\n",
		"rust/crates/a/src/lib.rs":     "",
		"rust/crates/a/src/probe.rs":   "#[test]\nfn probe() {}\n",
		"rust/crates/a/tests/suite.rs": "mod probe;\n",
		"rust/vendor/x/Cargo.toml":     "[package]\nname = \"x\"\nautotests = false\n\n[[test]]\nname = \"suite\"\npath = \"tests/suite.rs\"\n",
		"rust/vendor/x/src/lib.rs":     "",
		"rust/vendor/x/src/probe.rs":   "#[test]\nfn probe() {}\n",
		"rust/vendor/x/tests/suite.rs": "mod probe;\n",
		"ledger/test_probe.py":         "def test_probe():\n    pass\n",
		"ledger/vendor/test_probe.py":  "def test_probe():\n    pass\n",
		"checks/go.mod":                "module checks\n\ngo 1.22\n",
		"checks/vprobe_test.go":       "package checks\n\nimport \"testing\"\n\nfunc TestProbe(t *testing.T) {}\n",
		"checks/vendor/go.mod":        "module vendored\n\ngo 1.22\n",
		"checks/vendor/probe_test.go": "package vendored\n\nimport \"testing\"\n\nfunc TestProbeVendored(t *testing.T) {}\n",
		"app/x.test.ts":               "import { test } from 'vitest';\ntest('probe', () => {});\n",
		"app/package.json":            "{\"dependencies\": {\"vitest\": \"^2\"}}\n",
		"app/vendor/x.test.ts":        "import { test } from 'vitest';\ntest('probe', () => {});\n",
		"app/vendor/package.json":     "{\"dependencies\": {\"vitest\": \"^2\"}}\n",
	})
	const want = "cargo test --manifest-path rust/crates/a/Cargo.toml --lib -- "
	for _, tc := range []struct{ word, prefix, want string }{
		{"probe", "", want + "probe"},
		{"probe::", "", want + "probe::"},
		{"rust/crates/a/src/probe.rs", "", want + "probe::"},
		{"test_probe", "", "cd ledger && python3 -B -m pytest test_probe.py"},
		{"TestProbe", "", "cd checks && go test -count=1 -v -run ^(TestProbe)$ ./"},
		{"x.test.ts", "app/", "cd app && npx vitest run x.test.ts"},
		// A path given under vendor itself still runs.
		{"rust/vendor/x/src/probe.rs", "", "cargo test --manifest-path rust/vendor/x/Cargo.toml --lib -- probe::"},
	} {
		_, lines, err := Command(repo, "HEAD", tc.prefix, []string{tc.word})
		if err != nil || strings.Join(lines, "; ") != tc.want {
			t.Errorf("%s: got %q %v, want %q", tc.word, lines, err, tc.want)
		}
	}
}

func TestByNameRunsATestBehindACargoFeatureWithItsFeatures(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"rust/crates/g/Cargo.toml":           "[package]\nname = \"g\"\n\n[features]\nsimplex = []\nplain = []\n",
		"rust/crates/g/src/lib.rs":           "#[cfg(feature = \"simplex\")]\nmod gated;\npub mod plain_ungated;\n#[cfg(any(feature = \"either\", feature = \"other\"))]\nmod any_of;\n#[cfg(all(feature = \"either\", test))]\nmod inline;\n// the simplex gate over a commented mod\n#[cfg(feature = \"simplex\")] // the simplex gate\nmod commented;\n#[cfg(all(not(feature = \"plain\"), target_feature = \"sse2\"))]\nmod without; // not feature = \"gone\"\n",
		"rust/crates/g/src/without.rs":       "#[test]\nfn a_without_one() {}\n",
		"rust/crates/g/src/gated.rs":         "#[test]\nfn a_gated_one() {}\n",
		"rust/crates/g/src/plain_ungated.rs": "#[test]\nfn an_ungated_one() {}\n",
		// A file two levels down, whose own gate stands under an attribute of its own line.
		"rust/crates/g/src/deep/mod.rs":    "#[cfg(test)]\n#[cfg(feature = \"plain\")]\nmod inside;\n",
		"rust/crates/g/src/deep/inside.rs": "#[test]\nfn deep_one() {}\n",
		// A gate of two features, and a gated mod whose neighbour's attribute stands on the line above it.
		"rust/crates/g/src/any_of.rs": "#[test]\nfn any_one() {}\n#[test]\nfn all_one() {}\n",
		"rust/crates/g/src/inline.rs": "#[cfg(feature = \"samel\")]\nmod samel;\n#[cfg(feature = \"tight\")]\nmod tight;\n\n#[cfg(test)]\nmod tight_tests {\n    #[test]\n    fn tight_one() {}\n}\n",
		"rust/crates/g/src/samel.rs":  "// a module of its own\n",
		// A gate with a comment after it, over a comment line.
		"rust/crates/g/src/commented.rs": "#[test]\nfn a_commented_one() {}\n",
	})
	const want = "cargo test --manifest-path rust/crates/g/Cargo.toml --features simplex --lib -- "
	for _, tc := range []struct{ word, want string }{
		{"a_gated_one", want + "a_gated_one"},
		{"rust/crates/g/src/gated.rs", want + "gated::"},
		{"an_ungated_one", "cargo test --manifest-path rust/crates/g/Cargo.toml --lib -- an_ungated_one"},
		{"a_without_one", "cargo test --manifest-path rust/crates/g/Cargo.toml --lib -- a_without_one"},
		{"deep_one", "cargo test --manifest-path rust/crates/g/Cargo.toml --features plain --lib -- deep_one"},
		{"any_one", "cargo test --manifest-path rust/crates/g/Cargo.toml --features either,other --lib -- any_one"},
		{"all_one", "cargo test --manifest-path rust/crates/g/Cargo.toml --features either,other --lib -- all_one"},
		// tight_one stands in inline.rs, whose own gate is cfg(all(feature = "either", test)): it takes that
		// feature and not the samel of the mod written above it.
		{"tight_one", "cargo test --manifest-path rust/crates/g/Cargo.toml --features either --lib -- tight_one"},
		{"a_commented_one", want + "a_commented_one"},
	} {
		_, lines, err := Command(repo, "HEAD", "", []string{tc.word})
		if err != nil || strings.Join(lines, "; ") != tc.want {
			t.Errorf("%s: got %q %v, want %q", tc.word, lines, err, tc.want)
		}
	}
}

// The feature a gate wants off, or that only a comment or a cfg_attr names, is not switched on: the test would leave the build.
func TestByNameLeavesAFeatureOffThatNoGateAsksFor(t *testing.T) {
	repo := committedRepo(t, map[string]string{
		"rust/crates/g/Cargo.toml":   "[package]\nname = \"g\"\n\n[features]\nfast = []\n",
		"rust/crates/g/src/lib.rs":   "#[cfg(not(feature = \"fast\"))]\nmod slow;\n\n// feature = \"fast\" has its own\nmod noted;\n\n#[cfg_attr(feature = \"fast\", allow(dead_code))]\nmod eased;\n",
		"rust/crates/g/src/slow.rs":  "#[test]\nfn a_slow_one() {}\n",
		"rust/crates/g/src/noted.rs": "#[test]\nfn a_noted_one() {}\n",
		"rust/crates/g/src/eased.rs": "#[test]\nfn an_eased_one() {}\n",
	})
	for _, name := range []string{"a_slow_one", "a_noted_one", "an_eased_one"} {
		_, lines, err := Command(repo, "HEAD", "", []string{name})
		if want := "cargo test --manifest-path rust/crates/g/Cargo.toml --lib -- " + name; err != nil || strings.Join(lines, "; ") != want {
			t.Errorf("%s: got %q %v, want %q", name, lines, err, want)
		}
	}
}

func TestByNameLeavesOutAFileWithNoTestInItsName(t *testing.T) {
	repo := byNameRepo(t)
	for _, word := range []string{"test_a_plain_one", "Kept"} {
		if command, _, err := Command(repo, "HEAD", "", []string{word}); err == nil {
			t.Errorf("%s: sent %q, want a refusal: the file's name holds no test", word, command)
		}
	}
}
