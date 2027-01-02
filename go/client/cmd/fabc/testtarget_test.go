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
		{script("cp " + own + " /tmp/x"), "is a file of this machine"},
		{script("mv " + own + " /tmp/x"), "is a file of this machine"},
		{script("sudo cp " + own + " /tmp/x"), "is a file of this machine"},
		{script("cp -t /tmp " + own), "is a file of this machine"},
		{script("pip install -r " + own), "is a file of this machine"},
		{script("cp target/app " + own + " && bash " + own), ""},
		{script("cp target/app " + own + " 2>/dev/null && bash " + own), ""},
		{script("cp target/app " + own + " > log; bash " + own), ""},
		{script("install -d " + own), ""},
		{script("install -m 644 /tmp/x " + own + " && cat " + own), ""},
		{script("bash " + own), "is a file of this machine"},
		{script("bash -c 'bash " + own + "'"), "is a file of this machine"},
		{script("cat > " + abs("/tmp/x.sh") + "; bash " + own), "is a file of this machine"},
	} {
		got := missingTestTarget(repo, tree, c.command) + hubOnlyPath(repo, input, c.command)
		if c.refused == "" && got != "" || c.refused != "" &&
			!strings.Contains(got, "no test target named "+c.refused+" (its targets are ") &&
			!strings.Contains(got, "is a file of this machine") {
			t.Errorf("%q: refused %q, want %q", c.command, got, c.refused)
		}
	}
}

func TestMissingTestTargetNamesTheTargetThatHoldsTheModule(t *testing.T) {
	repo := t.TempDir()
	for name, text := range map[string]string{
		"rust/hold/Cargo.toml": "[package]\nname = \"hold\"\nautotests = false\n\n" +
			"[[test]]\nname = \"a\"\npath = \"tests/a.rs\"\n\n[[test]]\nname = \"suite\"\npath = \"tests/suite.rs\"\n",
		"rust/hold/tests/a.rs":         "mod only_in_a;\n",
		"rust/hold/tests/suite.rs":     "mod named_thing;\npub mod pub_named;\n#[path = \"pathed.rs\"]\nmod pathed_thing;\n",
		"rust/hold/tests/pub_named.rs": "",
		"rust/hold/tests/pathed.rs":    "",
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
	for _, c := range []struct {
		name    string
		want    string
		guessed string
	}{
		// The three shapes a module is wired by: `mod NAME;`, `pub mod NAME;`, and a `#[path = "..."]` line before it.
		{"named_thing", "cargo test -p hold --test suite named_thing::", "--test a"},
		{"pathed_thing", "cargo test -p hold --test suite pathed_thing::", "--test a"},
		{"pub_named", "cargo test -p hold --test suite pub_named::", "--test a"},
		// The holder is named wherever it stands: this one is a module of a, not of suite.
		{"only_in_a", "cargo test -p hold --test a only_in_a::", ""},
		// Nothing holds it, and git not answering are the same to the refusal: today's words, and no proposal.
		{"gone", "", "--test a"},
		{"gone", "", "--test suite"},
	} {
		got := missingTestTarget(repo, tree, []string{"cargo", "test", "-p", "hold", "--test", c.name})
		if !strings.Contains(got, "no test target named "+c.name+" (its targets are a, suite)") {
			t.Errorf("--test %s: refusal %q lost the targets it has", c.name, got)
		}
		if c.want != "" && !strings.Contains(got, c.want) {
			t.Errorf("--test %s: refusal %q does not name the target that holds it, want %q", c.name, got, c.want)
		}
		if c.guessed != "" && strings.Contains(got, c.guessed) {
			t.Errorf("--test %s: refusal %q proposes %q, which is not proved to hold it", c.name, got, c.guessed)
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

func TestInputWordAndNonExecutableFile(t *testing.T) {
	repo := makeGitRepo(t)
	write := func(dir, name, text string, mode os.FileMode) string {
		t.Helper()
		file := filepath.Join(dir, name)
		if err := os.MkdirAll(filepath.Dir(file), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(file, []byte(text), mode); err != nil {
			t.Fatal(err)
		}
		return file
	}
	write(repo, "spec/requests/x_spec.rb", "RSpec.describe do\nend\n", 0o644)
	write(repo, "spec/KEEP", "the folder git holds, so its read is of the tree and not of the disk\n", 0o644)
	write(repo, "package.json", `{"name":"app","devDependencies":{"vitest":"^3"}}`, 0o644)
	write(repo, "test/routes/a.test.ts", "test('a', () => {})\n", 0o644)
	write(repo, "test/routes/b.test.ts", "test('b', () => {})\n", 0o644)
	write(repo, "apps/web/package.json", `{"name":"web","devDependencies":{"vitest":"^3"}}`, 0o644)
	write(repo, "apps/web/vitest.config.ts", "import { defineConfig } from 'vitest/config'\n", 0o644)
	write(repo, "apps/web/src/example.test.ts", "test('example', () => {})\n", 0o644)
	write(repo, "apps/api/package.json", `{"name":"api","scripts":{"test":"vitest run"}}`, 0o644)
	write(repo, "apps/api/src/example.test.ts", "test('example', () => {})\n", 0o644)
	write(repo, "services/goapi/go.mod", "module example/target\n\ngo 1.22\n", 0o644)
	write(repo, "services/goapi/assets/package.json", `{"name":"assets"}`, 0o644)
	write(repo, "services/goapi/example_test.go", "package target\n", 0o644)
	write(repo, "services/gopkg/plain.go", "package gopkg\n", 0o644)
	write(repo, "services/gopkg/plain_test.go", "package gopkg\n\nimport \"testing\"\n\nfunc TestPlain(t *testing.T) {}\n", 0o644)
	write(repo, "services/rustcrate/Cargo.toml", "[package]\nname = \"rustcrate\"\n", 0o644)
	write(repo, "services/rustcrate/src/lib.rs", "#[test]\nfn works() {}\n", 0o644)
	write(repo, "services/plain/README.md", "No test runner configured here.\n", 0o644)
	addProgram(t, repo, "bin/run.sh", "#!/bin/sh\necho hi\n")
	input := write(t.TempDir(), "ctx1/run.sh", "#!/bin/sh\n", 0o755)
	other := "/bin/sh"
	for _, tc := range []struct {
		name    string
		args    []string
		submit  bool
		refusal string
	}{
		{"a file of the tree with no exec bit", []string{"--", "spec/requests/x_spec.rb"}, false, "not a program"},
		{"the same file by its own path", []string{"--", "./spec/requests/x_spec.rb"}, false, "bundle exec rspec spec/requests/x_spec.rb"},
		{"a .test.ts file after --", []string{"--", "test/routes/a.test.ts"}, false, "fab test"},
		{"two .test.ts files after --", []string{"--", "test/routes/a.test.ts", "test/routes/b.test.ts"}, false, "fab test"},
		{"a value with a space before -- is quoted", []string{"--input", "dir with space", "--", "test/routes/a.test.ts"}, false, `"dir with space"`},
		{"a flag word after -- leaves no line", []string{"--", "test/routes/a.test.ts", "--env", "MSG=hi there"}, false, "not a program"},
		{"an executable script with the bit", []string{"--", "./bin/run.sh"}, true, ""},
		{"an executable script of the tree", []string{"--", "bin/run.sh"}, true, ""},
		// A bare word with no slash is still a program of PATH, even where a folder of the tree shares its name.
		{"a bare word that names a folder of the tree", []string{"--", "spec"}, true, ""},
		{"a vitest folder as first word", []string{"--", "apps/web"}, false, "npx vitest run --root apps/web"},
		{"a package.json folder as first word", []string{"--", "apps/api"}, false, "npx vitest run --root apps/api"},
		{"a Go folder as first word", []string{"--", "services/goapi"}, false, "go -C services/goapi test ./..."},
		{"a Go folder with no go.mod of its own", []string{"--", "services/gopkg"}, false, "go test ./services/gopkg/..."},
		{"a Rust folder as first word", []string{"--", "services/rustcrate"}, false, "cargo test -p rustcrate"},
		{"a folder with no known runner", []string{"--", "services/plain"}, false, "is a folder of the repository and not a program"},
		// Parent folder with no manifest of its own does not borrow a nested child manifest.
		{"a parent folder holding child manifests", []string{"--", "apps/"}, false, "is a folder of the repository and not a program"},
		{"a folder by the trailing slash it was typed with", []string{"--", "apps/web/"}, false, "npx vitest run --root apps/web"},
		{"a folder with repeated trailing slashes", []string{"--", "apps/web//"}, false, "npx vitest run --root apps/web"},
		{"repo root dot slash as first word", []string{"--", "./"}, false, "npx vitest run"},
		{"a bare word that shares a name with a file here", []string{"--", "f.txt"}, true, ""},
		{"a word under --input", []string{"--input", filepath.Dir(input), "--", "bash", input}, true, ""},
		{"a word that is not under --input", []string{"--input", filepath.Dir(input), "--", "bash", other}, true, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			c := &canned{t: t, jobID: "job_acceptance", project: "proj_env"}
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op == "input.check" {
					return map[string]any{"ok": true, "held": true, "chunk_bytes": 1 << 20}
				}
				return c.handle(op, fields)
			})
			args := append([]string{"test", "--repo", repo, "--quiet", "--detach", "--no-supersede"}, tc.args...)
			said, code := captureStderr(t, args)
			submits := 0
			for _, r := range s.Seen() {
				if r.Op == "job.submit" {
					submits++
				}
			}
			if tc.submit != (submits == 1) || tc.submit && code != 0 {
				t.Fatalf("exit = %d, submits = %d: %s", code, submits, said)
			}
			if tc.refusal != "" && (!strings.Contains(said, tc.refusal) || submits != 0) {
				t.Fatalf("the refusal does not say %q, or a job was spent: %s", tc.refusal, said)
			}
			if tc.name == "a parent folder holding child manifests" && strings.Contains(said, "vitest") {
				t.Fatalf("parent folder with no manifest of its own must not suggest child runner: %s", said)
			}
			if tc.name == "a .test.ts file after --" || tc.name == "two .test.ts files after --" ||
				tc.name == "a value with a space before -- is quoted" {
				line := readyLineOf(said)
				if !strings.HasPrefix(line, "fab test ") {
					t.Fatalf("the ready line does not begin with the verb: %q", line)
				}
				if strings.Contains(line, " -- ") {
					t.Fatalf("the ready line kept the -- it was told to drop: %q", line)
				}
				for _, want := range []string{"--quiet", "--detach", "--no-supersede"} {
					if !strings.Contains(line, want) {
						t.Fatalf("the ready line drops the flag %s: %q", want, line)
					}
				}
				if tc.name == "a .test.ts file after --" {
					if !strings.HasSuffix(line, "test/routes/a.test.ts") {
						t.Fatalf("the ready line does not end with the file: %q", line)
					}
				} else if tc.name == "two .test.ts files after --" &&
					!strings.Contains(line, "test/routes/a.test.ts test/routes/b.test.ts") {
					t.Fatalf("the ready line does not hold both files in order: %q", line)
				} else if tc.name == "a value with a space before -- is quoted" &&
					!strings.Contains(line, `"dir with space"`) {
					t.Fatalf("the ready line does not hold the quoted value: %q", line)
				}
				pasted, _ := captureStderr(t, strings.Fields(line)[1:])
				if strings.Contains(pasted, "unknown argument") {
					t.Fatalf("the line offered as the call that works is itself refused: %s", pasted)
				}
			}
			if tc.name == "a flag word after -- leaves no line" && strings.Contains(said, "ready to copy") {
				t.Fatalf("a line that cannot run was offered: %s", said)
			}
			if tc.name == "a word under --input" {
				if !strings.Contains(said, "$FAB_INPUT_DIR/run.sh") {
					t.Fatalf("the acceptance does not name the form that works on a node: %s", said)
				}
			}
			if tc.name == "a word that is not under --input" && strings.Contains(said, "$FAB_INPUT_DIR") {
				t.Fatalf("a word that is not under --input was told about it: %s", said)
			}
		})
	}
}

func TestSlippedFlagBeforeASecondSeparatorIsNamed(t *testing.T) {
	repo := makeGitRepo(t)
	scratch := t.TempDir()
	own := filepath.Join(scratch, "run.sh")
	if err := os.WriteFile(own, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	c := &canned{t: t, jobID: "job_slip", project: "proj_env"}
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "input.check" {
			return map[string]any{"ok": true, "held": true, "chunk_bytes": 1 << 20}
		}
		return c.handle(op, fields)
	})
	said, code := captureStderr(t, []string{"test", "--repo", repo, "--quiet", "--detach", "--no-supersede", "--",
		"ref", "f288341f", "--patch", own, "--", "bash", "-c", "cargo test"})
	if code == 0 {
		t.Fatalf("the slipped flag was spent: exit 0\n%s", said)
	}
	if !strings.Contains(said, "ref has a space") {
		t.Fatalf("the slip is not named: %s", said)
	}
	if !strings.Contains(said, "fab test --ref f288341f --patch "+own+" -- bash -c 'cargo test'") {
		t.Fatalf("the corrected line is not given whole: %s", said)
	}
	if strings.Contains(said, "is a file of this machine") {
		t.Fatalf("the hub-only file's refusal stands first: %s", said)
	}
	for _, words := range [][]string{{"patch", "-p1"}, {"patch", "-p1", "<", "x"}, {"ref", "f288341f"},
		{"docker", "run", "--rm", "IMG", "cargo", "test", "--", "--nocapture"}} {
		said, _ = captureStderr(t, append([]string{"test", "--repo", repo, "--quiet", "--detach", "--no-supersede", "--"}, words...))
		if strings.Contains(said, "has a space") {
			t.Fatalf("%q: a real program of a flag's name was told it slipped: %s", words, said)
		}
	}
}

// readyLineOf pulls the ready-to-copy line out of a refusal: the line after "ready to copy:".
func readyLineOf(said string) string {
	const mark = "ready to copy:"
	i := strings.Index(said, mark)
	if i < 0 {
		return ""
	}
	rest := said[i+len(mark):]
	// The line stands on the next line, indented: skip the break and its indent, then take that line whole.
	rest = strings.TrimLeft(rest, " \t\n")
	if j := strings.IndexByte(rest, '\n'); j >= 0 {
		rest = rest[:j]
	}
	return strings.TrimSpace(rest)
}
