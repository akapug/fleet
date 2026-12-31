package byname

import (
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func initNarrowRepo(t *testing.T, files map[string]string) (string, string) {
	t.Helper()
	dir := t.TempDir()
	for rel, body := range files {
		full := filepath.Join(dir, rel)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	git := func(args ...string) string {
		cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@t", "GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@t")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	git("init", "-q")
	git("add", ".")
	git("commit", "-q", "-m", "init")
	return dir, git("rev-parse", "HEAD")
}

// danger: refusal: narrowing a plain cargo test -p CRATE NAME to the wrong target would silently drop a red test.
func TestNarrowCargoTest(t *testing.T) {
	repo, tip := initNarrowRepo(t, map[string]string{
		"rust/Cargo.toml": "[workspace]\nmembers = [\"crates/alpha\", \"crates/macroed\"]\n",
		"rust/crates/alpha/Cargo.toml": "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\nautotests = false\n" +
			"[[test]]\nname = \"suite_a\"\npath = \"tests/suite_a.rs\"\n[[test]]\nname = \"suite_b\"\npath = \"tests/suite_b.rs\"\n",
		"rust/crates/alpha/src/lib.rs":            "mod inner;\n#[cfg(test)]\nmod unit {\n#[test]\nfn only_in_lib() {}\n#[test]\nfn shared_name() {}\n#[test]\nfn prefix_lib_one() {}\n}\n",
		"rust/crates/alpha/src/inner.rs":          "#[cfg(test)]\nmod tests {\n#[test]\nfn deep_unit_case() {}\n}\n",
		"rust/crates/alpha/tests/suite_a.rs":      "mod door;\nmod helper_check;\n",
		"rust/crates/alpha/tests/door.rs":         "#[test]\nfn only_in_suite_a() {}\n#[test]\nfn shared_name() {}\n#[test]\nfn suite_a_part_one() {}\n#[test]\nfn suite_a_part_two() {}\n",
		"rust/crates/alpha/tests/helper_check.rs": "#[test]\nfn prefix_suite_one() {}\n",
		"rust/crates/alpha/tests/suite_b.rs":      "mod lock;\n",
		"rust/crates/alpha/tests/lock.rs":         "#[test]\nfn only_in_suite_b() {}\n",
		"rust/crates/macroed/Cargo.toml":          "[package]\nname = \"macroed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dev-dependencies]\nrstest = \"0.21\"\n",
		"rust/crates/macroed/src/lib.rs":          "#[test]\nfn plain_in_macroed() {}\n",
		// Each word stands in beta's suite one, and once more in a form that a reader of tests can miss.
		"rust/crates/beta/Cargo.toml":      "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
		"rust/crates/beta/src/lib.rs":      "#[test] fn one_line() {}\n#[cfg(test)]\n#[path = \"odd_file.rs\"]\nmod renamed;\n/// ```\n/// beta::Told::new();\n/// ```\npub struct Told;\npub fn called() {}\n",
		"rust/crates/beta/src/odd_file.rs": "#[test]\nfn unseen() {}\n",
		"rust/crates/beta/src/shared.rs":   "#[test]\nfn in_both() {}\n",
		"rust/crates/beta/src/main.rs":     "mod shared;\nfn main() {}\n",
		"rust/crates/beta/tests/one.rs":    "#[test]\nfn one_line_more() {}\n#[test]\nfn renamed_too() {}\n#[test]\nfn is_Told() {}\n#[test]\nfn only_here() { beta::called(); }\n#[test]\nfn called_twice() {}\n",
	})
	cases := []struct {
		name      string
		cmd, want []string
		wantNote  bool
	}{
		{"lib only", []string{"cargo", "test", "-p", "alpha", "only_in_lib"}, []string{"cargo", "test", "-p", "alpha", "--lib", "only_in_lib"}, true},
		{"suite only", []string{"cargo", "test", "-p", "alpha", "only_in_suite_a"}, []string{"cargo", "test", "-p", "alpha", "--test", "suite_a", "only_in_suite_a"}, true},
		{"both unchanged", []string{"cargo", "test", "-p", "alpha", "shared_name"}, []string{"cargo", "test", "-p", "alpha", "shared_name"}, false},
		{"none unchanged", []string{"cargo", "test", "-p", "alpha", "does_not_exist"}, []string{"cargo", "test", "-p", "alpha", "does_not_exist"}, false},
		{"suite path", []string{"cargo", "test", "-p", "alpha", "door::only_in_suite_a"}, []string{"cargo", "test", "-p", "alpha", "--test", "suite_a", "door::only_in_suite_a"}, true},
		{"lib path", []string{"cargo", "test", "-p", "alpha", "inner::tests::deep_unit_case"}, []string{"cargo", "test", "-p", "alpha", "--lib", "inner::tests::deep_unit_case"}, true},
		{"substring 1 suite", []string{"cargo", "test", "-p", "alpha", "suite_a_part"}, []string{"cargo", "test", "-p", "alpha", "--test", "suite_a", "suite_a_part"}, true},
		{"substring 2 targets", []string{"cargo", "test", "-p", "alpha", "prefix_"}, []string{"cargo", "test", "-p", "alpha", "prefix_"}, false},
		{"rstest unchanged", []string{"cargo", "test", "-p", "macroed", "plain_in_macroed"}, []string{"cargo", "test", "-p", "macroed", "plain_in_macroed"}, false},
		{"keeps exact ignored skip", []string{"cargo", "test", "-p", "alpha", "--", "lock::only_in_suite_b", "--exact", "--ignored", "--skip", "other"}, []string{"cargo", "test", "-p", "alpha", "--test", "suite_b", "--", "lock::only_in_suite_b", "--exact", "--ignored", "--skip", "other"}, true},
		{"one-line test elsewhere", []string{"cargo", "test", "-p", "beta", "one_line"}, []string{"cargo", "test", "-p", "beta", "one_line"}, false},
		{"module under another file name", []string{"cargo", "test", "-p", "beta", "renamed"}, []string{"cargo", "test", "-p", "beta", "renamed"}, false},
		{"test in a doc comment", []string{"cargo", "test", "-p", "beta", "Told"}, []string{"cargo", "test", "-p", "beta", "Told"}, false},
		{"library file the program mounts too", []string{"cargo", "test", "-p", "beta", "in_both"}, []string{"cargo", "test", "-p", "beta", "in_both"}, false},
		{"beta suite only", []string{"cargo", "test", "-p", "beta", "only_here"}, []string{"cargo", "test", "-p", "beta", "--test", "one", "only_here"}, true},
		{"every crate asked", []string{"cargo", "test", "--all", "-p", "alpha", "only_in_lib"}, []string{"cargo", "test", "--all", "-p", "alpha", "only_in_lib"}, false},
		{"has --test unchanged", []string{"cargo", "test", "-p", "alpha", "--test", "suite_a", "only_in_suite_a"}, []string{"cargo", "test", "-p", "alpha", "--test", "suite_a", "only_in_suite_a"}, false},
		{"shell cd && cargo", []string{"sh", "-c", "cd rust && cargo test -p alpha only_in_suite_a -- --nocapture"}, []string{"sh", "-c", "cd rust && cargo test -p alpha --test suite_a only_in_suite_a -- --nocapture"}, true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, note := NarrowCargoTest(repo, tip, tc.cmd)
			if !slices.Equal(got, tc.want) || (note != "") != tc.wantNote {
				t.Fatalf("got %q (note=%q), want %q (wantNote=%v)", got, note, tc.want, tc.wantNote)
			}
		})
	}
}
