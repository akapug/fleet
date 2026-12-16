package main

import (
	"encoding/json"
	"errors"
	"os"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/fabdtest"
)

func TestAnEmptyDeniedIsNamedFromTheRequest(t *testing.T) {
	fields := map[string]any{"project": "proj", "repo": "web"}
	hint := deniedHint(&fabd.Refused{Code: "DENIED"}, "trunk.declare", fields)
	if !strings.Contains(hint, "project proj, repo web") || !strings.Contains(hint, "fab trunk declare") {
		t.Fatalf("an empty DENIED was not named: %q", hint)
	}
	for _, err := range []error{&fabd.Refused{Code: "DENIED", Detail: "needs a domain admin"}, &fabd.Refused{Code: "INVALID"}, errors.New("x")} {
		if hint := deniedHint(err, "trunk.declare", fields); hint != "" {
			t.Fatalf("%v: a refusal that says why got a hint %q", err, hint)
		}
	}
}

func TestWorkflowRequestPreservesSpellings(t *testing.T) {
	cases := []struct {
		kind string
		args []string
		op   string
	}{
		{"trunk", []string{"declare", "--ref", "refs/heads/main", "--dry-run"}, "trunk.declare"},
		{"pr", []string{"open", "lane", "--tip", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "--base", "main", "--title", "synthetic"}, "pr.open"},
		{"pr", []string{"reviews", "7"}, "pr.reviews"},
		{"pr", []string{"merge", "7", "--tip", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}, "pr.merge"},
	}
	for _, c := range cases {
		op, _, _, err := workflowRequest(c.kind, c.args)
		if err != nil || op != c.op {
			t.Fatalf("%v: %s %v", c.args, op, err)
		}
	}
}

func TestWorkflowRequestRefusesUnknownOrContradictoryInputs(t *testing.T) {
	cases := [][]string{{"declare", "--apply", "--dry-run"}, {"declare", "--grant", "admin"}, {"declare", "--ref", "x", "--ref", "y"}, {"declare", "extra"}, {"declare", "--base-revision", "bad"}, {"declare", "--apply", "--apply"}}
	for _, args := range cases {
		if _, _, _, err := workflowRequest("trunk", args); err == nil {
			t.Fatalf("admitted %v", args)
		}
	}
	for _, args := range [][]string{{"reviews", "-7"}, {"merge", "0"}, {"open", "lane", "--title"}, {"reviews", "7", "8"}} {
		if _, _, _, err := workflowRequest("pr", args); err == nil {
			t.Fatalf("admitted %v", args)
		}
	}
}

// The staging proof invokes this compiled test entry against its real native
// socket. No registration/default route is activated in the checkout.
func TestWorkflowProofClient(t *testing.T) {
	raw := os.Getenv("WORKFLOW_PROOF_ARGS")
	if raw == "" {
		// Ordinary unit runs exercise the same wire path against a bounded
		// synthetic peer. The staging proof can still supply its real socket.
		server := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
			if op != "pr.reviews" || fields["project"] != "fixture-project" || fields["repo"] != "fixture-repo" || fields["number"] != float64(7) {
				t.Errorf("wrong workflow request: %s %v", op, fields)
				return map[string]any{"ok": false, "error": "INVALID"}
			}
			return map[string]any{"ok": true, "reviews": []any{map[string]any{"body": "synthetic read"}}}
		})
		fabdtest.Env(t, server, "fixture-project", "fixture-repo")
		defer func() {
			if len(server.Seen()) != 1 {
				t.Errorf("wanted one workflow call, got %v", server.Seen())
			}
		}()
		raw = `["pr", "reviews", "7"]`
	}
	var args []string
	if err := json.Unmarshal([]byte(raw), &args); err != nil || len(args) < 2 {
		t.Fatal("no real input", err)
	}
	if rc := cmdWorkflow(args[0], args[1:]); rc != 0 {
		t.Fatalf("client exit %d", rc)
	}
}
