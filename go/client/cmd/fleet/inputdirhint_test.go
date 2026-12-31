package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestBareFabInputDirUnderANonShellIsRefusedWithTheLineThatWorks(t *testing.T) {
	dir := t.TempDir()
	script := filepath.Join(dir, "guard.py")
	if err := os.WriteFile(script, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name   string
		args   []string
		said   bool
		ownInp bool     // the line names the caller's own --input folder
		wrap   []string // the wrappers, kept as they stand in front of bash -c
		words  []string // the caller's own words from the program on, under bash -c
	}{
		{"python3 with the bare word", []string{"test", "--input", script, "--", "python3", "$FAB_INPUT_DIR/guard.py"}, true, true, nil, []string{"python3", "$FAB_INPUT_DIR/guard.py"}},
		{"the same in bash -c", []string{"test", "--input", script, "--", "bash", "-c", "python3 \"$FAB_INPUT_DIR/guard.py\""}, false, false, nil, nil},
		{"env VAR=x python3 with the bare word", []string{"test", "--input", script, "--", "env", "VAR=x", "python3", "$FAB_INPUT_DIR/guard.py"}, true, true, []string{"env", "VAR=x"}, []string{"python3", "$FAB_INPUT_DIR/guard.py"}},
		{"the bare word with no --input", []string{"test", "--", "python3", "$FAB_INPUT_DIR/guard.py"}, true, false, nil, []string{"python3", "$FAB_INPUT_DIR/guard.py"}},
		{"the variable in braces", []string{"test", "--input", script, "--", "python3", "${FAB_INPUT_DIR}/guard.py"}, true, true, nil, []string{"python3", "${FAB_INPUT_DIR}/guard.py"}},
		{"a word the caller's shell filled in", []string{"test", "--input", script, "--", "python3", filepath.Join(dir, "guard.py")}, false, false, nil, nil},
		{"ksh is a shell too", []string{"test", "--input", script, "--", "ksh", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind sudo -u root", []string{"test", "--input", script, "--", "sudo", "-u", "root", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind env -u X", []string{"test", "--input", script, "--", "env", "-u", "X", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind timeout 60", []string{"test", "--input", script, "--", "timeout", "60", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind nice -n 5", []string{"test", "--input", script, "--", "nice", "-n", "5", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind sudo --user root", []string{"test", "--input", script, "--", "sudo", "--user", "root", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind setsid", []string{"test", "--input", script, "--", "setsid", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"python3 behind timeout is still no shell", []string{"test", "--input", script, "--", "timeout", "60", "python3", "$FAB_INPUT_DIR/guard.py"}, true, true, []string{"timeout", "60"}, []string{"python3", "$FAB_INPUT_DIR/guard.py"}},
		{"the shell behind sudo --user=root", []string{"test", "--input", script, "--", "sudo", "--user=root", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind nice --adjustment=5", []string{"test", "--input", script, "--", "nice", "--adjustment=5", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind timeout --foreground", []string{"test", "--input", script, "--", "timeout", "--foreground", "60", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind setsid --wait", []string{"test", "--input", script, "--", "setsid", "--wait", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind env --ignore-environment", []string{"test", "--input", script, "--", "env", "--ignore-environment", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"the shell behind sudo --preserve-env", []string{"test", "--input", script, "--", "sudo", "--preserve-env", "bash", "-c", "python3 $FAB_INPUT_DIR/guard.py"}, false, false, nil, nil},
		{"a word with a space keeps its pieces apart", []string{"test", "--input", script, "--", "python3", "$FAB_INPUT_DIR/my guard.py"}, true, true, nil, []string{"python3", "$FAB_INPUT_DIR/my guard.py"}},
		{"own-kernel -r -- with a shell passes", []string{"test", "--input", script, "--", "own-kernel", "-r", "--", "contrib/box/in-machine", "sh", "-c", "exec bash \"$FAB_INPUT_DIR/run.sh\""}, false, false, nil, nil},
		{"own-kernel -r -- with python3 is refused", []string{"test", "--input", script, "--", "own-kernel", "-r", "--", "python3", "$FAB_INPUT_DIR/guard.py"}, true, true, []string{"own-kernel", "-r", "--"}, []string{"python3", "$FAB_INPUT_DIR/guard.py"}},
		{"env with the variable in a front word", []string{"test", "--input", script, "--", "env", "PYTHONPATH=$FAB_INPUT_DIR/lib", "python3", "x.py"}, true, true, []string{"env"}, []string{"PYTHONPATH=$FAB_INPUT_DIR/lib", "python3", "x.py"}},
		{"env with a space in a front word", []string{"test", "--input", script, "--", "env", "A=a b", "python3", "$FAB_INPUT_DIR/guard.py"}, true, true, []string{"A=a b"}, []string{"python3", "$FAB_INPUT_DIR/guard.py"}},
		{"env -C with the variable as the flag's value", []string{"test", "--input", script, "--", "env", "-C", "$FAB_INPUT_DIR", "python3", "guard.py"}, true, true, nil, []string{"env", "-C", "$FAB_INPUT_DIR", "python3", "guard.py"}},
		{"sudo -u with the variable as the flag's value", []string{"test", "--input", script, "--", "sudo", "-u", "$FAB_INPUT_DIR/user", "python3", "guard.py"}, true, true, nil, []string{"sudo", "-u", "$FAB_INPUT_DIR/user", "python3", "guard.py"}},
	} {
		got := inputDirRefusal(tc.args)
		if (got != "") != tc.said {
			t.Errorf("%s: %q, want said %v", tc.name, got, tc.said)
			continue
		}
		if !tc.said {
			continue
		}
		// The line that works: the wrappers at the front, the program and its words under bash -c.
		want := bashForm(append(tc.wrap, tc.words...), len(tc.wrap))
		if !strings.Contains(got, want) {
			t.Errorf("%s: the line that works (%s) is not in it:\n  got: %s", tc.name, want, got)
		}
		if strings.Contains(got, "--input "+script) != tc.ownInp {
			t.Errorf("%s: the caller's own --input is %s: %q", tc.name, map[bool]string{true: "named", false: "not named"}[tc.ownInp], got)
		}
	}
}

// Check the full command independently of bashForm: a suffix alone can hide an orphaned flag.
func TestInputDirWrapperBoundary(t *testing.T) {
	for _, tc := range []struct {
		cmd  []string
		want string
	}{
		{[]string{"timeout", "5", "env", "-u", "nice", "-C", "$FAB_INPUT_DIR", "python3"}, `timeout 5 bash -c 'env -u nice -C "$FAB_INPUT_DIR" python3'`},
		{[]string{"env", "--chdir=${FAB_INPUT_DIR}", "python3"}, `bash -c 'env --chdir="${FAB_INPUT_DIR}" python3'`},
		{[]string{"sudo", "--user", "time", "-g", "$FAB_INPUT_DIR", "prog"}, `bash -c 'sudo --user time -g "$FAB_INPUT_DIR" prog'`},
		{[]string{"env", "--", "A=$FAB_INPUT_DIR", "prog"}, `env -- bash -c 'A="$FAB_INPUT_DIR" prog'`},
		{[]string{"env", "-v", "A=$FAB_INPUT_DIR", "prog"}, `env -v bash -c 'A="$FAB_INPUT_DIR" prog'`},
		{[]string{"env", "-C", "", "prog", "$FAB_INPUT_DIR"}, `env -C '' bash -c 'prog "$FAB_INPUT_DIR"'`},
		{[]string{"env", "-C", "$FAB_INPUT_DIR"}, ""},
		{[]string{"env", "A=$FAB_INPUT_DIR", "-C"}, ""},
		{[]string{"env", "--", "sh", "-c", "prog $FAB_INPUT_DIR"}, ""},
		{[]string{"timeout", "--", "5", "prog", "$FAB_INPUT_DIR"}, `timeout -- 5 bash -c 'prog "$FAB_INPUT_DIR"'`},
		{nil, ""},
	} {
		got := inputDirRefusal(append([]string{"test", "--input=fixture", "--"}, tc.cmd...))
		if tc.want == "" {
			if got != "" {
				t.Errorf("%q: unexpected refusal %s", tc.cmd, got)
			}
		} else if !strings.HasSuffix(got, ": fab test --input fixture -- "+tc.want) {
			t.Errorf("%q: want %s, got %s", tc.cmd, tc.want, got)
		}
	}
}

// A command whose FAB_INPUT_DIR the caller's own shell filled in was sent as "/measure.py" and failed on the node.
func TestInputDirFilledInByTheCallersShellIsSaid(t *testing.T) {
	dir := t.TempDir()
	script := filepath.Join(dir, "measure.py")
	if err := os.WriteFile(script, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		here string
		args []string
		said bool
	}{
		{"", []string{"test", "--input", dir, "--", "sh", "-c", "python3 /measure.py"}, true},
		{"", []string{"test", "--input=" + script, "--", "python3", "/measure.py"}, true},
		{"/jobs/a/in", []string{"test", "--input", dir, "--", "python3", "/jobs/a/in/measure.py"}, true},
		{"", []string{"test", "--input", dir, "--", "sh", "-c", "python3 $FAB_INPUT_DIR/measure.py"}, false},
		{"", []string{"test", "--input", dir, "--", "bash", "-c", `python3 "$FAB_INPUT_DIR"/measure.py`}, false},
		{"", []string{"test", "--input", dir, "--", "/usr/bin/env", "true"}, false},
		{"", []string{"test", "--", "python3", "/measure.py"}, false},
	} {
		if got := inputDirHint(tc.args, tc.here); strings.Contains(got, "single quotes") != tc.said {
			t.Errorf("%q: %q, want said %v", tc.args, got, tc.said)
		}
	}
}
