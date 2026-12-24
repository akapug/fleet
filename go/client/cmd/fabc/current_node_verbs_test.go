package main

import (
	"slices"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

// One rule in the help, the setting and the job's line: a node named in the verb is a wish that may move
// (placement.verb_pin_is_preference), and --strict WHY with --host NODE holds it.
func TestHelpSaysANodeInTheVerbIsAWish(t *testing.T) {
	pages := map[string]string{"--help": helpText}
	for _, verb := range []string{"test", "build", "run"} {
		pages[verb] = verbHelp(verb)
	}
	for name, page := range pages {
		for _, promise := range []string{"held there", "waits for that node", "the hard pin", "a hard pin"} {
			if strings.Contains(page, promise) {
				t.Errorf("%s promises %q of a node named in the verb", name, promise)
			}
		}
		for _, want := range []string{"a wish that may", "--host NODE --strict WHY, the one form that holds it", "placement.verb_pin_is_preference"} {
			if !strings.Contains(page, want) {
				t.Errorf("%s does not say %q", name, want)
			}
		}
	}
	for verb, naming := range nodeVerbs {
		if _, known := verbs[verb]; !known {
			t.Errorf("nodeVerbs has %q, which fab does not", verb)
		}
		if naming == boundToNode && !strings.Contains(boundLine(t), verb) {
			t.Errorf("the help's line of bound verbs leaves out %q", verb)
		}
	}
	for _, verb := range strings.Split(strings.Fields(boundLine(t))[1], "|") {
		if nodeVerbs[verb] != boundToNode {
			t.Errorf("the help calls %q bound, the table does not", verb)
		}
	}
}

func boundLine(t *testing.T) string {
	t.Helper()
	for _, line := range strings.Split(helpText, "\n") {
		if strings.Contains(line, "is bound to the one it names") {
			return line
		}
	}
	t.Fatal("the help has no line for the verbs bound to a node")
	return ""
}

func placementSent(s *fabdtest.Server) map[string]any {
	for _, request := range s.Seen() {
		if request.Op == "job.submit" {
			placement, _ := request.Fields["placement"].(map[string]any)
			return placement
		}
	}
	return nil
}

// Every verb that places a job sends the node as a wish: the stamp fabd reads as one, or no --strict with --fallback; the
// caller's own WHY goes as it is.
func TestEveryJobVerbSendsItsNodeAsAWish(t *testing.T) {
	for verb, naming := range nodeVerbs {
		if naming != wishForNode {
			continue
		}
		for _, c := range []struct {
			flags  []string
			strict any
		}{{nil, nodeVerbWhy}, {[]string{"--fallback"}, nil}, {[]string{"--strict", "hardware A/B"}, "hardware A/B"}} {
			t.Run(verb+" "+strings.Join(c.flags, " "), func(t *testing.T) {
				repo := makeGitRepo(t)
				answer := (&canned{t: t, jobID: "job_wish", project: "proj_env"}).handle
				s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
					if op == "node.pin" {
						return map[string]any{"ok": true, "kind": "host", "word": fields["word"]}
					}
					return answer(op, fields)
				})
				argv := append([]string{"node-a", verb, "--repo", repo, "--quiet"}, c.flags...)
				tail := []string{"--", "true"}
				if verb == "jest" || verb == "vitest" || verb == "js" {
					// These run in a package's checkout; without one they stop before the submit, so their pin is read alone.
					if got := nodeVerbPin("node-a", append(slices.Clone(c.flags), tail...)); got[1] != "node-a" || (c.strict == nodeVerbWhy) != slices.Contains(got, nodeVerbWhy) {
						t.Fatalf("pin = %q", got)
					}
					return
				}
				if code := run(append(argv, tail...)); code != 0 {
					t.Fatalf("exit = %d", code)
				}
				placement := placementSent(s)
				if placement["host"] != "node-a" || placement["strict"] != c.strict {
					t.Fatalf("placement = %v, want host node-a and strict %v", placement, c.strict)
				}
			})
		}
	}
}

// Every verb that acts on a node sends that node's name and places no job, and `fab NODE VERB` is refused with its form.
func TestEveryNodeVerbIsBoundToTheNodeItNames(t *testing.T) {
	lines := map[string][]string{
		"maint": {"maint", "node-a", "2", "ram", "swap"}, "node": {"node", "drain", "node-a"}, "gc": {"gc", "node-a"},
		"book": {"book", "node-a", "--hours", "1", "--cores", "2", "--purpose", "a run"}, "want": {"want", "node-a", "2"},
		"wake": {"wake", "node-a"}, "sleep": {"sleep", "node-a"}, "down": {"down", "node-a"}, "up": {"up", "node-a"},
	}
	for verb, naming := range nodeVerbs {
		if naming != boundToNode {
			continue
		}
		t.Run(verb, func(t *testing.T) {
			line, ok := lines[verb]
			if !ok {
				t.Fatalf("no line here for %q: give one", verb)
			}
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any { return map[string]any{"ok": true} })
			run(line)
			named := false
			for _, request := range s.Seen() {
				if request.Op == "job.submit" || request.Op == "node.pin" {
					t.Fatalf("fab %s sent %s", verb, request.Op)
				}
				for _, value := range request.Fields {
					named = named || value == "node-a"
				}
			}
			if !named {
				t.Fatalf("fab %s sent no request naming node-a: %+v", strings.Join(line, " "), s.Seen())
			}
			before := len(s.Seen())
			if code := run([]string{"node-a", verb, "--", "true"}); code == 0 || len(s.Seen()) != before {
				t.Fatalf("fab node-a %s: exit %d after %d requests; it must send nothing", verb, code, len(s.Seen())-before)
			}
		})
	}
}
