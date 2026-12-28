package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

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
