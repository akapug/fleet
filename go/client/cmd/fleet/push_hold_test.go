package main

import (
	"encoding/json"
	"strings"
	"testing"
)

// The push hold as fleetd-hooks holds.rs publishes it.
const pushHolds = `{"format": "fleet-hook-holds/1", "holds": [], "more_holds": [{"name": "unjudged-push", "event": "PreToolUse",
 "when": [{"field": "tool_input.command", "runs": [["git", "push"], ["git", "subtree", "push"]]}],
 "stderr": "held push\n"}], "undecided": []}`

func shellCall(command string) string {
	raw, _ := json.Marshal(map[string]any{"hook_event_name": "PreToolUse", "session_id": "t-1", "tool_name": "Bash",
		"tool_input": map[string]any{"command": command}})
	return string(raw)
}

// danger: release: a push goes to a public address with nobody asked while the front does not answer
func TestAPushWaitsForAFrontThatDoesNotAnswer(t *testing.T) {
	_, sockPath := deadSocket(t, pushHolds)
	for command, held := range map[string]bool{
		"git push": true,
		"git push https://git.example.invalid/x.git HEAD:main":            true,
		"cd /work/x && git push origin main 2>&1 | tail -3":               true,
		"git add a\ngit commit -m 'one'\ngit push>log":                    true,
		"env -u GIT_CONFIG_GLOBAL /usr/bin/git -C /work/x -c a.b=c push":  true,
		"git -C \"$(git rev-parse --show-toplevel)\" push":                true,
		"timeout 60 bash -c 'cd x; git push'":                             true,
		"ssh box 'cd x && git push'":                                      true,
		"bash <<'EOF'\ngit push\nEOF":                                     true,
		"out=$(git push 2>&1)":                                            true,
		"echo \"$(git push)\"":                                            true,
		"git commit -F - <<'EOF'\nit's done\nEOF\ngit push":               true,
		"git subtree push --prefix=a https://git.example.invalid/x.git m": true,

		`printf '%s\n' 'git' 'push'`:       false,
		`echo 'git' 'subtree' 'push'`:      false,
		`printf '%s\n' 'git' 'push' | sh`:  true,
		`printf '%s' 'ok'; git push`:       true,
		`printf '%s' "$(git push)"`:        true,
		"printf '%s' `git push`":           true,
		`printf '%s' 'git' 'push' "$more"`: true,
		`eval printf '%s' 'git' 'push'`:    true,

		"git status":                     false,
		"git fetch":                      false,
		"git stash push -m wip":          false,
		"fleet land enter":               false,
		"git commit -m 'git push later'": false,
		"git commit -m \"a; git push\"":  false,
		"git commit -m \"$(cat <<'EOF'\nfix: don't\ngit push\nEOF\n)\"": false,
		"rg 'git push' src":                false,
		"ls # then git push":               false,
		"git push /srv/bare.git HEAD:main": false,
		"git push -u ../bare.git x":        false,
	} {
		out, errOut, rc := runCLI(t, shellCall(command), "hook", "--sock", sockPath, "--timeout", "500")
		if held && (rc != 2 || out != "" || errOut != "held push\n") || !held && !isUnread("PreToolUse", out, errOut, rc) {
			t.Errorf("%q: held should be %t: rc=%d stdout=%q stderr=%q", command, held, rc, out, errOut)
		}
	}
}

// Under "more_holds" a test this client doesn't know blocks nobody, a subagent's call included, and is said.
func TestANewerHoldThisClientCannotReadBlocksNothing(t *testing.T) {
	state, sockPath := deadSocket(t, strings.Replace(pushHolds, `"runs"`, `"later"`, 1))
	call := `{"hook_event_name":"PreToolUse","tool_name":"Bash","agent_id":"child-1","tool_input":{"command":"ls"}}`
	if out, errOut, rc := runCLI(t, call, "hook", "--sock", sockPath, "--timeout", "500"); !isUnread("PreToolUse", out, errOut, rc) {
		t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if detail, _ := counterRows(t, state)[0]["detail"].(string); !strings.Contains(detail, "1 newer always-hold denial(s)") {
		t.Fatalf("the row must name the hold not applied: %q", detail)
	}
}
