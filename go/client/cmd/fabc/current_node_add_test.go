package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

// fakeSSH puts a stand-in for ssh on PATH: it goes to 192.0.2.7:2222 as me, keeps the first line of each script it is
// handed in the file it answers, and says that the check and the way back went well; setup is what the setup says.
func fakeSSH(t *testing.T, setup ...string) string {
	t.Helper()
	dir := t.TempDir()
	log := filepath.Join(dir, "log")
	fake := "#!/bin/sh\ncase \" $* \" in\n*' -G '*) printf 'user me\\nhostname 192.0.2.7\\nport 2222\\n'; exit 0;;\n*' -O '*) exit 0;;\nesac\nIFS= read -r s; echo \"$s\" >> " + log +
		"\ncase $s in check) echo checked=yes;; setup) echo '" + strings.Join(setup, "\n") + "';; leave) echo clean=yes;; esac\n"
	if err := os.WriteFile(filepath.Join(dir, "ssh"), []byte(fake), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+":"+os.Getenv("PATH"))
	return log
}

// A join fabd refuses in the end (it cannot sign in there itself) must not leave fab's key line on a machine that is not
// ours: the client runs fabd's leave script over the same login and has fabd forget the key.
func TestNodeAddThatFailsLeavesNoKeyBehind(t *testing.T) {
	log := fakeSSH(t, "root=/home/op/fab-lent-rented")
	var actions []string
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		action, _ := fields["action"].(string)
		actions = append(actions, action)
		switch action {
		case "ask":
			return map[string]any{"ok": true, "check_sh": "check\n"}
		case "key":
			return map[string]any{"ok": true, "tag": "fab-lent-rented-1", "setup_sh": "setup\n", "leave_sh": "leave\n"}
		case "join":
			if fields["address"] != "192.0.2.7" || fields["user"] != "me" {
				t.Errorf("joined with %v", fields)
			}
			return map[string]any{"ok": false, "error": "UNAVAILABLE", "detail": "fab itself cannot sign in"}
		}
		return map[string]any{"ok": true}
	})
	if code := run([]string{"node", "add", "rented", "--ssh", "me@somewhere:2222", "--project", "p", "--yes"}); code == 0 {
		t.Fatal("a refused join exited 0")
	}
	ran, _ := os.ReadFile(log)
	if got := strings.Fields(string(ran)); strings.Join(got, " ") != "check setup leave" {
		t.Fatalf("ran there: %v", got)
	}
	if strings.Join(actions, " ") != "ask key join drop" {
		t.Fatalf("asked fabd: %v", actions)
	}
}

// Several machines at once: with no yes and nobody at the terminal they are only looked at, and with one the machine that
// cannot be taken stops no other. An agent reads each one's own end in one document.
func TestNodeAddTakesSeveralMachinesEachWithItsOwnEnd(t *testing.T) {
	log := fakeSSH(t, "root=/home/op/fab-lent-x", "said=a folder of 40 GB in memory")
	var asked []string
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		action, node := fields["action"].(string), fields["node"].(string)
		asked = append(asked, action+" "+node)
		switch {
		case action == "ask":
			return map[string]any{"ok": true, "check_sh": "check\n"}
		case action == "key" && node == "lab-2":
			return map[string]any{"ok": false, "error": "CONFLICT", "detail": "lab-2 cannot be taken as it is"}
		case action == "key":
			return map[string]any{"ok": true, "tag": "t", "setup_sh": "setup\n", "leave_sh": "leave\n", "fit": map[string]any{"lines": []string{"Good for: builds."}}}
		case action == "join":
			return map[string]any{"ok": true, "lent": map[string]any{"node": node}}
		}
		return map[string]any{"ok": true}
	})
	add := []string{"node", "add", "lab", "--ssh", "me@a", "--ssh", "me@b", "--ssh", "me@c", "--project", "p", "--json"}
	run(add)
	if want := []string{"ask lab-1", "key lab-1", "ask lab-2", "key lab-2", "ask lab-3", "key lab-3", "drop lab-1", "drop lab-3"}; !slices.Equal(asked, want) {
		t.Fatalf("with no yes: %v", asked)
	}
	if ran, _ := os.ReadFile(log); strings.Contains(string(ran), "setup") {
		t.Fatalf("with no yes it ran %s", ran)
	}
	asked = nil
	out, code := captureStdout(t, append(add, "--yes"))
	if code == 0 || !slices.Equal(asked[6:], []string{"join lab-1", "join lab-3"}) {
		t.Fatalf("exit %d, asked %v", code, asked)
	}
	var doc struct {
		Machines []struct {
			Name   string
			Joined bool
			Error  string
			Notes  []string
		}
	}
	if err := json.Unmarshal([]byte(out), &doc); err != nil || len(doc.Machines) != 3 {
		t.Fatalf("%v in %s", err, out)
	}
	if a, b, c := doc.Machines[0], doc.Machines[1], doc.Machines[2]; !a.Joined || b.Joined || !c.Joined || b.Error == "" || len(a.Notes) != 1 {
		t.Fatalf("each its own end: %+v", doc.Machines)
	}
}

func TestNodeAddReadsAListWithNames(t *testing.T) {
	got, err := addNames("", []string{"-"}, strings.NewReader("# the lab\n\nold-pc me@192.0.2.7\nbig me@192.0.2.8:2222\n"))
	if err != nil || len(got) != 2 || got[0].name != "old-pc" || got[1].target != "me@192.0.2.8:2222" {
		t.Fatalf("%v %v", got, err)
	}
	for _, bad := range []string{"", "me@192.0.2.7\n", "a me@x\na me@y\n", "a b c\n"} {
		if got, err := addNames("", []string{"-"}, strings.NewReader(bad)); err == nil {
			t.Fatalf("%q gave %v", bad, got)
		}
	}
}

// A person whose ssh gets nowhere is told why and the way on, not an exit code.
func TestNodeAddSaysWhyAMachineDoesNotAnswer(t *testing.T) {
	for _, c := range []struct{ said, address, want, not string }{
		{"ssh: connect to host 192.168.1.9 port 22: Connection timed out", "192.168.1.9", "inside a home or office network", ""},
		{"ssh: connect to host 203.0.113.7 port 22: No route to host", "203.0.113.7", "as every home router does", "inside a home"},
		{"ssh: connect to host 203.0.113.7 port 22: Connection refused", "203.0.113.7", "openssh-server", "tailscale"},
		{"ssh: Could not resolve hostname old-pc: Name or service not known", "old-pc", "no computer called old-pc", ""},
		{"me@203.0.113.7: Permission denied (publickey).", "203.0.113.7", "does not take this login", "tailscale"},
	} {
		got := whyNoAnswer(c.said, c.address)
		if !strings.Contains(got, c.want) || c.not != "" && strings.Contains(got, c.not) {
			t.Errorf("%s: %q", c.said, got)
		}
	}
	if got := whyNoAnswer("bash: line 1: awk: not found", "203.0.113.7"); got != "" {
		t.Errorf("an unknown word was explained: %q", got)
	}
}

// Preview asks fabd with preview=true and drops nothing when no key was made; --yes mints the key only after the preview.
func TestNodeAddPreviewDoesNotMintKeyBeforeYes(t *testing.T) {
	fakeSSH(t, "root=/home/op/fab-lent-box")
	var calls []string
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		action, _ := fields["action"].(string)
		preview, _ := fields["preview"].(bool)
		if preview {
			calls = append(calls, action+":preview")
		} else {
			calls = append(calls, action)
		}
		fit := map[string]any{"lines": []string{"Good for: builds."}}
		if action == "ask" {
			return map[string]any{"ok": true, "check_sh": "check\n"}
		}
		if action == "key" && preview {
			return map[string]any{"ok": true, "fit": fit}
		}
		if action == "key" {
			return map[string]any{"ok": true, "tag": "t", "setup_sh": "setup\n", "leave_sh": "leave\n", "fit": fit}
		}
		if action == "join" {
			return map[string]any{"ok": true, "lent": map[string]any{"node": "box"}}
		}
		return map[string]any{"ok": true}
	})
	add := []string{"node", "add", "box", "--ssh", "me@a", "--project", "p", "--json"}
	if code := run(add); code != 0 {
		t.Fatalf("preview exited %d", code)
	}
	if want := []string{"ask", "key:preview"}; !slices.Equal(calls, want) {
		t.Fatalf("preview calls: got %v, want %v", calls, want)
	}
	calls = nil
	if code := run(append(add, "--yes")); code != 0 {
		t.Fatalf("--yes exited %d", code)
	}
	if want := []string{"ask", "key:preview", "key", "join"}; !slices.Equal(calls, want) {
		t.Fatalf("--yes calls: got %v, want %v", calls, want)
	}
}
