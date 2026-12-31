package main

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// /tmp/i is left ABSENT, as in the live case: the order's command reads an image the hub does not hold, so it is not a
// hub file and does not refuse. /tmp/m is the file the hub holds and the command MAKES, so it is sent.
// danger: refusal: fab refuses a command that makes its own path before using it and would run on the node
func TestHubOnlyPathMakerStandsBeforeTheUse(t *testing.T) {
	repo := t.TempDir()
	// A plain file of this machine under /tmp, the hub's own: /tmp is left out of machineDirs on purpose.
	mk := func(name string) string {
		p := filepath.Join("/tmp", "fab-17973-"+name)
		if err := os.WriteFile(p, []byte("x\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.Remove(p) })
		return p
	}
	m := mk("m")     // the folder the case mounts on; the hub holds it and the command MAKES it
	py := mk("p.py") // a program the hub holds and no maker makes
	run := mk("run.sh")
	r := mk("r")
	tt := mk("t")
	// The image the case reads is ABSENT on the hub, as in the live case.
	i := "/tmp/fab-17973-i"

	script := func(s string) []string { return []string{"bash", "-c", s} }
	var bad []string
	for _, c := range []struct {
		command []string
		refused string
		why     string
	}{
		// The case of the order, with /tmp/m a file of this machine: the command MAKES /tmp/m before it uses it, so it
		// is sent. The words a script opens with (set, cd, a wrapper, an assignment) do not stop the maker.
		{script("mkdir -p " + m + " && mount -o loop " + i + " " + m), "", "mkdir before the mount"},
		{script("set -e; mkdir -p " + m + " && mount -o loop " + i + " " + m), "", "set -e before the maker"},
		{script("set -euo pipefail\nmkdir -p " + m + " && mount -o loop " + i + " " + m), "", "set -euo pipefail before the maker"},
		{script("cd /tmp && mkdir -p " + m + " && mount -o loop " + i + " " + m), "", "cd before the maker"},
		{script("sudo mkdir -p " + m + " && mount -o loop " + i + " " + m), "", "sudo before the maker"},
		{script("FOO=1 mkdir -p " + m + " && mount -o loop " + i + " " + m), "", "an assignment before the maker"},
		{script("mkdir -p " + m), "", "the maker alone"},
		// The order's own case, where the image /tmp/i is made too (truncate): both paths are made, so it is sent.
		{script("truncate -s 200M " + i + " && mkfs.ext4 -qF " + i + " && mkdir -p " + m + " && mount -o loop " + i + " " + m), "",
			"the case of the order"},
		{script("echo hi > " + r + " && cat " + r), "", "a > onto the path"},
		{script("touch " + tt + " && cat " + tt), "", "touch before the use"},

		{script("mkdir -p " + m + " && python3 " + py), "is a file of this machine", "mkdir of another path before python3"},
		{script("mkdir -p " + m + " && bash " + run), "is a file of this machine", "mkdir of another path before bash"},
		{[]string{"python3", py}, "is a file of this machine", "python3 /tmp/x.py, no script"},
		{script("python3 " + py), "is a file of this machine", "python3 /tmp/x.py in a script"},
		{script("mount -o loop " + i + " " + m), "is a file of this machine", "no maker at all, mount reads /tmp/m"},
	} {
		got := hubOnlyPath(repo, "", c.command)
		ok := c.refused == "" && got == "" ||
			c.refused != "" && strings.Contains(got, "is a file of this machine")
		if !ok {
			bad = append(bad, fmt.Sprintf("%s: command %q: refused %q, want %q", c.why, c.command, got, c.refused))
		}
	}
	if len(bad) > 0 {
		t.Errorf("%d wrong:\n  %s", len(bad), strings.Join(bad, "\n  "))
	}
}
