package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func logicalLand(state, job, candidate string) map[string]any {
	return map[string]any{"ok": true, "land_operation": "land-1", "revision": 1,
		"state": state, "phase": state, "current_candidate_job": job, "reviewed_tip": "reviewed-lane",
		"reviewed_tree": "reviewed-tree", "candidate_tip": candidate, "candidate_tree": "candidate-tree",
		"target_ref": "refs/heads/main", "reason": nil, "candidates": []any{
			map[string]any{"job": "old-candidate", "state": "SUCCEEDED", "tip": "old-tip"},
			map[string]any{"job": job, "state": state, "tip": candidate}}}
}

func TestLandV2FollowsLogicalOperationNotSuccessfulCandidate(t *testing.T) {
	calls := 0
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		switch op {
		case "job.submit":
			if fields["agreement_ref"].(map[string]any)["hash"] != "digest" || fields["key"] != "same-submit" {
				t.Fatalf("submit = %v", fields)
			}
			return map[string]any{"ok": true, "job": "old-candidate", "project_id": "proj_env", "land_operation": "land-1",
				"current_candidate_job": "new-candidate", "state": "ACTIVE", "replayed": true}
		case "land.status":
			calls++
			if fields["land_operation"] != "land-1" || fields["project"] != "proj_env" || fields["repo"] != "repo_env" || fields["timeout_ms"] == nil {
				t.Fatalf("status scope/wait = %v", fields)
			}
			if calls == 1 {
				return logicalLand("ACTIVE", "new-candidate", "composed-new")
			}
			if fields["seen_revision"] != float64(1) {
				t.Fatalf("not an event wait: %v", fields)
			}
			return logicalLand("LANDED", "new-candidate", "composed-new")
		default:
			t.Fatalf("v2 must not follow candidate success or resume automatically: %s %v", op, fields)
			return nil
		}
	})
	text, code := captureStdout(t, []string{"land", "--tip", strings.Repeat("a", 40), "--agreement-ref",
		`{"domain":"meld","id":"a","version":1,"hash":"digest"}`, "--key", "same-submit", "--quiet"})
	if code != 0 || !strings.Contains(text, "LANDED candidate C composed-new") || !strings.Contains(text, "reviewed L reviewed-lane") || strings.Contains(text, "LANDED candidate C reviewed-lane") {
		t.Fatalf("logical result = %q exit %d", text, code)
	}
	if len(s.Seen()) != 3 {
		t.Fatalf("calls = %v", s.Seen())
	}
}

func TestLandV2ReplayDoesNotReplenishDeferredBudget(t *testing.T) {
	for _, state := range []string{"DEFERRED_UPSTREAM", "UNKNOWN", "SUCCEEDED"} {
		t.Run(state, func(t *testing.T) {
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op == "job.submit" {
					return map[string]any{"ok": true, "job": "old-candidate", "project_id": "proj_env", "land_operation": "land-1", "state": "SUCCEEDED", "replayed": true}
				}
				if op != "land.status" {
					t.Fatalf("replay tried %s", op)
				}
				reply := logicalLand(state, "old-candidate", "old-tip")
				reply["next_action"], reply["not_before"] = "land.resume with a new key", 100
				return reply
			})
			text, code := captureStdout(t, []string{"land", "--tip", strings.Repeat("a", 40), "--key", "same-submit", "--quiet"})
			if code != 94 || strings.Contains(text, "\nLANDED ") || len(s.Seen()) != 2 {
				t.Fatalf("state %s = %q exit %d calls %v", state, text, code, s.Seen())
			}
		})
	}
}

func TestLandStatusRetainsImmutableHistory(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "land.status" || fields["timeout_ms"] != nil || fields["key"] != nil {
			t.Fatalf("read mutated/waited: %s %v", op, fields)
		}
		return logicalLand("DEFERRED_UPSTREAM", "new-candidate", "composed-new")
	})
	text, code := captureStdout(t, []string{"land", "status", "land-1", "--json"})
	var result map[string]any
	if err := json.Unmarshal([]byte(text), &result); err != nil {
		t.Fatal(err)
	}
	if code != 94 || len(result["candidates"].([]any)) != 2 || len(s.Seen()) != 1 {
		t.Fatalf("history/status = %s exit %d", text, code)
	}
}

func TestLandWholeCommandKindIsVisibleInTextAndJSON(t *testing.T) {
	for _, asJSON := range []bool{false, true} {
		t.Run(map[bool]string{false: "text", true: "json"}[asJSON], func(t *testing.T) {
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op != "land.status" {
					t.Fatalf("unexpected call %s", op)
				}
				reply := logicalLand("LANDED", "candidate-job", "composed")
				reply["qualification_kind"] = "WHOLE_COMMAND_SUCCEEDED"
				reply["test_execution"] = "not-observed"
				return reply
			})
			args := []string{"land", "status", "land-1"}
			if asJSON {
				args = append(args, "--json")
			}
			text, code := captureStdout(t, args)
			if code != 0 || !strings.Contains(text, "WHOLE_COMMAND_SUCCEEDED") || strings.Contains(text, "TESTS_PASSED") {
				t.Fatalf("whole command = %q exit %d", text, code)
			}
			if asJSON {
				var result map[string]any
				if err := json.Unmarshal([]byte(text), &result); err != nil || result["test_execution"] != "not-observed" {
					t.Fatalf("json lost missing-test evidence: %q %v", text, err)
				}
			} else if !strings.Contains(text, "tests not observed") {
				t.Fatalf("text hides missing-test evidence: %q", text)
			}
		})
	}
}

func TestLandResumeUsesExplicitKeyAndSameOperation(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "land.resume" || fields["key"] != "resume-tranche-1" || fields["land_operation"] != "land-1" || fields["repo"] != "repo_env" {
			t.Fatalf("resume = %s %v", op, fields)
		}
		return logicalLand("ACTIVE", "next-candidate", "next-tip")
	})
	text, code := captureStdout(t, []string{"land", "resume", "land-1", "--key", "resume-tranche-1", "--detach"})
	if code != 0 || !strings.Contains(text, `"land_operation": "land-1"`) || len(s.Seen()) != 1 {
		t.Fatalf("resume = %s exit %d", text, code)
	}
	for _, args := range [][]string{{"land", "resume", "land-1"}, {"land", "status", "land-1", "--key", "no"},
		{"land", "resume", "land-1", "--key", "x", "--tip", "caller-composition"}, {"land", "status", "land-1", "--detach"}} {
		if code := run(args); code != 1 || len(s.Seen()) != 1 {
			t.Fatalf("invalid arguments reached wire: %v exit %d", args, code)
		}
	}
}

func TestLandV2DetachKeepsLogicalAndCandidateIdentities(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.submit" {
			t.Fatalf("detach waited: %s", op)
		}
		return map[string]any{"ok": true, "job": nil, "project_id": "proj_env", "land_operation": "land-1", "current_candidate_job": nil, "state": "READY_RECOMPOSE"}
	})
	text, code := captureStdout(t, []string{"land", "--tip", "reviewed-lane", "--key", "same-submit", "--detach", "--quiet"})
	if code != 0 || !strings.Contains(text, `"land_operation": "land-1"`) || !strings.Contains(text, `"current_candidate_job": null`) {
		t.Fatalf("detach = %s exit %d", text, code)
	}
}

func TestLandStatusRejectsMismatchedOrUnwaitableReply(t *testing.T) {
	for _, malformed := range []string{"identity", "revision", "candidate"} {
		t.Run(malformed, func(t *testing.T) {
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				reply := logicalLand("ACTIVE", "job", "tip")
				if malformed == "identity" {
					reply["land_operation"] = "another-operation"
				} else if malformed == "revision" {
					delete(reply, "revision")
				} else {
					reply["state"] = "LANDED"
					delete(reply, "candidate_tree")
				}
				return reply
			})
			if code := run([]string{"land", "status", "land-1", "--wait", "--quiet"}); code == 0 {
				t.Fatal("malformed status became success")
			}
		})
	}
}

func TestAgreementV2TransportPreservesRecordBytes(t *testing.T) {
	// Metadata is signed source DATA. The client must neither normalize it nor
	// compute its own Git delta/namespace/composition.
	record := "{\n  \"v\":2, \"binding\":\"lane-patch\", \"tip\":\"L\", \"tree\":\"LT\", \"base\":\"B\", \"base_tree\":\"BT\", \"target_ref\":\"refs/heads/main\", \"delta_algorithm\":\"git-diff-binary-full-index-no-renames-v1\", \"delta_sha256\":\"digest\", \"patch_id\":\"stable\", \"files\":[{\"path_b64\":\"/w==\"}], \"scope_digest\":\"scope\"\n}\n"
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "agreement.publish" || fields["record"] != record || fields["signature"] != "signed-v2" || fields["namespace"] != nil {
			t.Fatalf("changed signed bytes: %s %v", op, fields)
		}
		return map[string]any{"ok": true, "state": "AGREED", "tip": "L", "agreement_ref": map[string]any{"domain": "meld", "id": "a", "version": 1, "hash": "digest"}}
	})
	file := filepath.Join(t.TempDir(), "signed.json")
	body, _ := json.Marshal(map[string]string{"record": record, "signature": "signed-v2"})
	if err := os.WriteFile(file, body, 0600); err != nil {
		t.Fatal(err)
	}
	if code := run([]string{"agreement", "publish", "--file", file}); code != 0 || len(s.Seen()) != 1 {
		t.Fatalf("publish exit %d", code)
	}
}

func TestLandAgreementRefRejectsMalformedAndDryRun(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		t.Fatalf("invalid reference/preview reached backend: %s %v", op, fields)
		return nil
	})
	for _, ref := range []string{"null", "[]", "not-json"} {
		if code := run([]string{"land", "--tip", "L", "--agreement-ref", ref}); code != 1 {
			t.Fatalf("reference %s exit %d", ref, code)
		}
	}
	if code := run([]string{"land", "--tip", "L", "--dry-run", "--agreement-ref", `{}`}); code != 1 || len(s.Seen()) != 0 {
		t.Fatalf("preview evaluated agreement, exit %d", code)
	}
}
