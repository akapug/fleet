package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestMissingTestTarget(t *testing.T) {
	repo := t.TempDir()
	for name, text := range map[string]string{
		"rust/suited/Cargo.toml":     "[package]\nname = \"suited\"\nautotests = false\n\n[[test]]\nname = \"suite\"\npath = \"tests/suite.rs\"\n",
		"rust/suited/tests/suite.rs": "",
		"rust/suited/tests/keep.rs":  "",
		"open/Cargo.toml":            "[package]\nname = \"open\"\n\n[[test]]\nname = \"declared\"\npath = \"other.rs\"\n",
		"open/tests/flat.rs":         "",
		"open/tests/deep/main.rs":    "",
		"open/tests/deep/part.rs":    "",
	} {
		file := filepath.Join(repo, name)
		if err := os.MkdirAll(filepath.Dir(file), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(file, []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	for _, args := range [][]string{{"init", "-q"}, {"add", "-A"}} {
		if out, err := exec.Command("git", append([]string{"-C", repo}, args...)...).CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
	}
	out, err := exec.Command("git", "-C", repo, "write-tree").Output()
	if err != nil {
		t.Fatal(err)
	}
	tree := strings.TrimSpace(string(out))
	// The tree is read, not the disk.
	if err := os.RemoveAll(filepath.Join(repo, "open")); err != nil {
		t.Fatal(err)
	}
	script := func(s string) []string { return []string{"bash", "-c", s} }
	for _, c := range []struct {
		command []string
		refused string
	}{
		{[]string{"cargo", "test", "-p", "suited", "--test", "keep"}, "keep"},
		{[]string{"cargo", "test", "--package=suited", "--test=suite"}, ""},
		{[]string{"cargo", "test", "-p", "suited", "--test", "suite", "--", "--test", "keep"}, ""},
		{script("cd rust && timeout 600 cargo test -q -p suited --test suite --test keep 2>&1; echo rc=$?"), "keep"},
		{script("set -e\nexport A=1\ncargo clippy -p suited && RUST_LOG=x cargo test -psuited --test gone | tail -5"), "gone"},
		{[]string{"cargo", "test", "-p", "open", "--test", "flat", "--test", "deep", "--test", "declared"}, ""},
		{[]string{"cargo", "test", "-p", "open", "--test", "part"}, "part"},
		// Passed on doubt.
		{[]string{"cargo", "test", "-p", "elsewhere", "--test", "keep"}, ""},
		{[]string{"cargo", "test", "--test", "keep"}, ""},
		{[]string{"cargo", "test", "-p", "suited", "-p", "open", "--test", "keep"}, ""},
		{[]string{"cargo", "test", "-p", "suited", "--test", "ke*"}, ""},
		{script("git checkout -q other && cargo test -p suited --test keep"), ""},
		{script("echo x > rust/open/tests/new.rs; cargo test -p open --test new"), ""},
		{script("cd ../other && cargo test -p suited --test keep"), ""},
		{script("cargo test -p suited --test $T"), ""},
		{script("cargo test -p suited --test keep $(echo)"), ""},
		{script("cargo test -p suited --test 'keep"), ""},
		{[]string{"./run.sh", "cargo", "test", "-p", "suited", "--test", "keep"}, ""},
	} {
		got := missingTestTarget(repo, tree, c.command)
		if c.refused == "" && got != "" || c.refused != "" && !strings.Contains(got, "no test target named "+c.refused+" (targets: ") {
			t.Errorf("%q: refused %q, want %q", c.command, got, c.refused)
		}
	}
}
