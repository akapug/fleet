package main

import (
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestCompiledReadLeafHelpIsLocal(t *testing.T) {
	binary := filepath.Join(t.TempDir(), "fabc")
	if out, err := exec.Command("go", "build", "-o", binary, ".").CombinedOutput(); err != nil {
		t.Fatalf("build: %v: %s", err, out)
	}
	for _, shape := range [][]string{{"task", "show"}, {"task", "list"}, {"task", "priorities"}, {"work", "list"}} {
		for _, word := range []string{"--help", "-h", "help"} {
			t.Run(strings.Join(shape, "_")+"_"+word, func(t *testing.T) {
				cmd := exec.Command(binary, shape[0], shape[1], word)
				cmd.Env = []string{"PATH=/nonexistent", "HOME=" + t.TempDir()}
				out, err := cmd.CombinedOutput()
				if err != nil || !strings.Contains(string(out), "usage: fab "+shape[0]) {
					t.Fatalf("leaf help reached admission: %v: %s", err, out)
				}
			})
		}
	}
	// Help recognition must not consume selectors, literal flags, or mutations.
	for _, args := range [][]string{{"task", "show", "task/1", "--help"}, {"task", "list", "--", "--help"}, {"task", "assign", "--help"}} {
		cmd := exec.Command(binary, args...)
		cmd.Env = []string{"PATH=/nonexistent", "HOME=" + t.TempDir()}
		out, err := cmd.CombinedOutput()
		if err == nil || strings.Contains(string(out), "usage: fab task") {
			t.Errorf("non-help command changed admission: %v: %v: %s", args, err, out)
		}
	}
}
