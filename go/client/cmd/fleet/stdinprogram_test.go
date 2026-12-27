package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestProgramOnStandardInputIsRefusedBeforeAJob(t *testing.T) {
	fab := filepath.Join(t.TempDir(), "fab")
	if err := os.Symlink(buildClient(t), fab); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		stdin, line string
		refused     bool
	}{
		{"echo hi\n", "test -- sh -s", true},
		{"echo hi\n", "test --cores 1 -- bash", true},
		{"echo hi\n", "test -- bash -euo pipefail", true},
		{"print(1)\n", "test -- python3 -", true},
		{"print(1)\n", "test -- env A=1 timeout 60 python3 -I -", true},
		{"print(1)\n", "run -- python3", true},
		{"1\n", "ci run -- node -", true},
		{"1\n", "some-node test -- perl -w", true},
		{"", "test -- sh -s", false},
		{"x\n", "test -- curl -o -", false},
		{"x\n", "test -- tar -cf -", false},
		{"x\n", "test -- sh -c 'echo x | python3 -'", false},
		{"x\n", "test -- bash -lc true", false},
		{"x\n", "test -- sh run.sh", false},
		{"x\n", "test -- python3 -I -c pass", false},
		{"x\n", "test -- python3 -m pytest", false},
		{"x\n", "test -- node --version", false},
		{"x\n", "test -- cargo test", false},
	} {
		cmd := exec.Command(fab, strings.Fields(tc.line)...)
		cmd.Stdin = strings.NewReader(tc.stdin)
		cmd.Dir = t.TempDir()
		// No release around the built client and an empty home: a line that passes stops there, with no job sent.
		cmd.Env = []string{"PATH=" + os.Getenv("PATH"), "HOME=" + t.TempDir()}
		out, _ := cmd.CombinedOutput()
		refused := strings.Contains(string(out), "read its program from standard input")
		if refused != tc.refused {
			t.Errorf("fab %s with %q on stdin: refused %v, want %v\n%s", tc.line, tc.stdin, refused, tc.refused, out)
		}
		if refused && (cmd.ProcessState.ExitCode() != 1 || !strings.Contains(string(out), "--input FILE")) {
			t.Errorf("fab %s: exit %d and no form that works:\n%s", tc.line, cmd.ProcessState.ExitCode(), out)
		}
	}
}
