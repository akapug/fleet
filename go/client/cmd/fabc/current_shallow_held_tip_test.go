package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

func shallowCheckoutForTest(t *testing.T) (shallow, head, tree string) {
	t.Helper()
	gitRun := func(dir string, args ...string) string {
		t.Helper()
		cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
		cmd.Env = append(os.Environ(),
			"GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1",
			"GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@example.invalid",
			"GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@example.invalid")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v: %s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	tmp := t.TempDir()
	full := filepath.Join(tmp, "full")
	gitRun(tmp, "init", "-q", full)
	for n := 0; n < 2; n++ {
		if err := os.WriteFile(filepath.Join(full, "f.txt"), []byte(strconv.Itoa(n)+"\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		gitRun(full, "add", "f.txt")
		gitRun(full, "commit", "-qm", "c"+strconv.Itoa(n))
	}
	shallow = filepath.Join(tmp, "shallow")
	gitRun(tmp, "clone", "-q", "--depth", "1", "file://"+full, shallow)
	return shallow, gitRun(shallow, "rev-parse", "HEAD"), gitRun(shallow, "rev-parse", "HEAD^{tree}")
}

func TestCurrentShallowCheckoutHeldTipSubmitPath(t *testing.T) {
	shallow, head, tree := shallowCheckoutForTest(t)
	for _, tc := range []struct {
		name     string
		args     []string
		held     bool
		wantHead bool
	}{
		{"clean working tree held", []string{"test", "--repo", shallow, "--quiet", "--key", "k-wt-held", "--", "true"}, true, true},
		{"explicit ref held", []string{"test", "--repo", shallow, "--ref", head, "--quiet", "--key", "k-ref-held", "--", "true"}, true, true},
		{"clean working tree unheld", []string{"test", "--repo", shallow, "--quiet", "--key", "k-wt-miss", "--", "true"}, false, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var submittedTip string
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				switch op {
				case "source.check":
					if tc.held && fields["tip"] == head {
						return map[string]any{"ok": true, "tree": tree, "origin": "forge", "haves": []any{}, "pack_threads": 2}
					}
					return map[string]any{"ok": true, "tree": "", "origin": "bundle", "haves": []any{}, "pack_threads": 2}
				case "source.put":
					return map[string]any{"ok": true, "tree": tree}
				case "job.submit":
					submittedTip, _ = fields["tip"].(string)
					return map[string]any{"ok": true,
						"receipt":    `{"outcome":"ACCEPTED","receipt_id":"rcp_1","commit_seq":7}`,
						"replayed":   false,
						"job":        "job_shallow",
						"state":      "ACCEPTED",
						"project_id": "proj_env"}
				case "job.wait":
					return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED", map[string]any{"job_id": fields["job"], "revision": 2})}
				case "job.log":
					return map[string]any{"ok": true, "text": "", "next": 0, "eof": true}
				}
				return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}
			})
			if code := run(tc.args); code != 0 {
				t.Fatalf("fab %v exit = %d (seen=%+v)", tc.args, code, s.Seen())
			}
			if tc.wantHead && submittedTip != head {
				t.Fatalf("held shallow tip submitted %q, want HEAD %q", submittedTip, head)
			}
			if !tc.wantHead {
				if submittedTip == "" || submittedTip == head {
					t.Fatalf("unheld shallow tip submitted %q, want parentless snapshot != HEAD %q", submittedTip, head)
				}
				out, err := exec.Command("git", "-C", shallow, "rev-list", "--parents", "-n", "1", submittedTip).CombinedOutput()
				if err != nil || strings.TrimSpace(string(out)) != submittedTip {
					t.Fatalf("submitted snapshot %q is not parentless: %v %s", submittedTip, err, out)
				}
			}
		})
	}
}
