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
	scratch := t.TempDir()
	abs := func(name string) string {
		a, err := filepath.Abs(name)
		if err != nil {
			t.Fatal(err)
		}
		return a
	}
	write := func(name, text string) string {
		file := filepath.Join(scratch, name)
		if err := os.MkdirAll(filepath.Dir(file), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(file, []byte(text), 0o755); err != nil {
			t.Fatal(err)
		}
		return file
	}
	own := write("run.sh", "#!/bin/sh\n")
	link := filepath.Join(scratch, "link.sh")
	if err := os.Symlink(own, link); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(scratch, "dir.sh"), 0o755); err != nil {
		t.Fatal(err)
	}
	input := write("sent/run.sh", "#!/bin/sh\n")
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
		{[]string{"bash", own}, "is a file of this machine"},
		{[]string{"bash", "-c", "cargo test -p suited --test " + own}, "is a file of this machine"},
		// Passed on doubt: a link, a directory, a file --input ships, the programs every machine holds, a word that
		// names nothing here, a fleet home path a node may hold, and a word no shell here would spell out.
		{[]string{"bash", link}, ""},
		{[]string{"bash", filepath.Join(scratch, "dir.sh")}, ""},
		{[]string{"bash", "-c", "fab test --input " + input + " -- bash " + input}, ""},
		{[]string{"bash", abs("/bin/sh")}, ""},
		{[]string{"bash", abs("/usr/bin/env")}, ""},
		{[]string{"bash", abs("/tmp/task-15209-not-here.sh")}, ""},
		{[]string{"bash", abs("/home/op/task-15209.sh")}, ""},
		{[]string{"bash", own + " $(echo)"}, ""},
		{[]string{"bash", "relative/run.sh"}, ""},
		{script("cargo check -q > " + own + " 2>&1; tail -5 " + own), ""},
		{script("cargo test -q | tee " + own), ""},
		{script("cargo build -o " + own), ""},
		{script("cp target/app " + own), ""},
		{script("cat > " + own + "; bash " + own), ""},
		{script("cargo check -q >" + own + " 2>&1; tail -5 " + own), ""},
		{script("cargo test -q >>" + own), ""},
		{script("cargo check -q 2>" + own), ""},
		{script("cargo test -q &>" + own), ""},
		{script("echo 'log at " + own + "'"), ""},
		{script("bash " + own), "is a file of this machine"},
		{script("bash -c 'bash " + own + "'"), "is a file of this machine"},
		{script("cat > " + abs("/tmp/x.sh") + "; bash " + own), "is a file of this machine"},
	} {
		got := missingTestTarget(repo, tree, c.command) + hubOnlyPath(repo, input, c.command)
		if c.refused == "" && got != "" || c.refused != "" &&
			!strings.Contains(got, "no test target named "+c.refused+" (targets: ") &&
			!strings.Contains(got, "is a file of this machine") {
			t.Errorf("%q: refused %q, want %q", c.command, got, c.refused)
		}
	}
}

func TestHubOnlyPathIsRefusedBeforeAJob(t *testing.T) {
	repo := makeGitRepo(t)
	scratch := t.TempDir()
	write := func(name string) string {
		file := filepath.Join(scratch, name)
		if err := os.MkdirAll(filepath.Dir(file), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(file, []byte("#!/bin/sh\n"), 0o755); err != nil {
			t.Fatal(err)
		}
		return file
	}
	own, sent := write("run.sh"), write("sent/run.sh")
	for _, tc := range []struct {
		name   string
		input  string
		word   string
		refuse bool
	}{
		{"a file of this machine alone", "", own, true},
		{"a file --input ships", filepath.Dir(sent), sent, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			c := &canned{t: t, jobID: "job_hub_only", project: "proj_env"}
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op == "input.check" {
					return map[string]any{"ok": true, "held": true, "chunk_bytes": 1 << 20}
				}
				return c.handle(op, fields)
			})
			args := []string{"test", "--repo", repo, "--quiet", "--detach", "--no-supersede"}
			if tc.input != "" {
				args = append(args, "--input", tc.input)
			}
			said, code := captureStderr(t, append(args, "--", "bash", tc.word))
			submits := 0
			for _, r := range s.Seen() {
				if r.Op == "job.submit" {
					submits++
				}
			}
			if tc.refuse {
				if code == 0 || submits != 0 {
					t.Fatalf("exit = %d, submits = %d: %s", code, submits, said)
				}
				if !strings.Contains(said, "is a file of this machine") || !strings.Contains(said, "--input "+tc.word) {
					t.Fatalf("the refusal does not name the working form: %s", said)
				}
				return
			}
			if code != 0 || submits != 1 {
				t.Fatalf("exit = %d, submits = %d: %s", code, submits, said)
			}
		})
	}
}
