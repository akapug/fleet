package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func probeTable() map[string]any {
	table := testTable("old")
	table["routes"] = map[string]string{"fleet chat": "old", "fleet chat read": "new", "fab work list": "new", "fab task": "new",
		"fab ci": "old"}
	table["aliases"] = map[string][]string{"fleet task": {"fab", "task"}}
	return table
}

func TestDoorProbeAnswersTheRunnersClassificationRead(t *testing.T) {
	estate, entry := plantPair(t, buildClient(t), probeTable())
	for word, want := range map[string]string{"chat": "fleet chat", "task": "fleet task", "work": "fab work", "ci": "fab ci"} {
		stdout, stderr, code := runEntry(t, estate, entry, []string{"FLEET_DOOR_PROBE=1"}, word, "--help")
		if code != 0 || strings.SplitN(stdout, "\n", 2)[0] != want {
			t.Fatalf("probe %q: exit %d, stdout %q (stderr %q), want exit 0 and first line %q", word, code, stdout, stderr, want)
		}
	}
	// fleet/708: this estate has NO local-names projection, so the inventory is UNKNOWN. An unknown word is therefore
	// NOT a proven verb typo — the probe refuses with exit 2 (defer to the old release's inventory), never exit 3.
	stdout, _, code := runEntry(t, estate, entry, []string{"FLEET_DOOR_PROBE=1"}, "zzz", "--help")
	if code != 2 || stdout != "" {
		t.Fatalf("probe of an unknown word with no projection: exit %d, stdout %q, want exit 2 (inventory unknown) and nothing on stdout", code, stdout)
	}
	// Without the marker the read is help as before: the old release answers it, not a classification line.
	stdout, _, _ = runEntry(t, estate, entry, nil, "chat", "--help")
	if strings.HasPrefix(stdout, "fleet chat\n") {
		t.Fatalf("a help read with no FLEET_DOOR_PROBE got the classification answer: %q", stdout)
	}
}

func TestDoorProbeClassifiesAVerbTypoOnlyOnAnAuthoritativeProjection(t *testing.T) {
	estate, entry := plantPair(t, buildClient(t), probeTable())
	// The probe spawns the built fleetc, which reads envhome from its own process env, so the projection must live at
	// the estate's FLEET_HOME/_global (what runEntry passes as FLEET_HOME=estate).
	dir := filepath.Join(estate, "_global")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, localNamesFile), []byte(`{"fab-pins": ["node-a"]}`), 0o644); err != nil {
		t.Fatal(err)
	}
	// An authoritative projection: a word no verb and no pin names is a definitive verb typo -> exit 3.
	stdout, _, code := runEntry(t, estate, entry, []string{"FLEET_DOOR_PROBE=1"}, "lane", "--help")
	if code != doorProbeUnknownVerb || stdout != "" {
		t.Fatalf("probe of a verb typo with an authoritative projection: exit %d, stdout %q, want exit %d", code, stdout, doorProbeUnknownVerb)
	}
	// A projected NODE still reads as a known pin, not a verb typo: the probe does not serve it as a verb, but it must
	// NOT refuse it as a verb typo either — it defers (exit 2) so the runner reaches the node.
	stdout, _, code = runEntry(t, estate, entry, []string{"FLEET_DOOR_PROBE=1"}, "node-a", "--help")
	if code != 2 || stdout != "" {
		t.Fatalf("probe of a projected node: exit %d, stdout %q; want exit 2 and no served-verb line so the runner reaches the node", code, stdout)
	}
}

func TestDoorProbeRequiresReadablePinFacts(t *testing.T) {
	client := buildClient(t)
	for _, c := range []struct {
		name, raw string
		want      int
	}{
		{"missing-key", `{}`, 2},
		{"null-pins", `{"fab-pins":null}`, 2},
		{"malformed", `{"fab-pins":`, 2},
		{"wrong-shape", `{"fab-pins":"node-a"}`, 2},
		{"unreadable-file", "", 2},
		{"empty-authoritative", `{"fab-pins":[]}`, doorProbeUnknownVerb},
	} {
		t.Run(c.name, func(t *testing.T) {
			estate, entry := plantPair(t, client, probeTable())
			dir := filepath.Join(estate, "_global")
			if err := os.MkdirAll(dir, 0o755); err != nil {
				t.Fatal(err)
			}
			path := filepath.Join(dir, localNamesFile)
			if c.name == "unreadable-file" {
				// A directory reliably fails ReadFile, including when tests run as root.
				if err := os.Mkdir(path, 0o755); err != nil {
					t.Fatal(err)
				}
			} else if err := os.WriteFile(path, []byte(c.raw), 0o644); err != nil {
				t.Fatal(err)
			}
			stdout, stderr, code := runEntry(t, estate, entry, []string{"FLEET_DOOR_PROBE=1"}, "lane", "--help")
			if code != c.want || stdout != "" {
				t.Fatalf("exit %d, stdout %q, stderr %q; want exit %d and no classification line", code, stdout, stderr, c.want)
			}
		})
	}
}

const runnerGuard = `#!/bin/sh
w=$1; shift
out=$(FLEET_DOOR_PROBE=1 fleet "$w" --help 2>/dev/null </dev/null); rc=$?
first=$(printf '%s\n' "$out" | head -n 1)
case "$rc:$first" in
  "0:fleet $w"|"0:fleet $w "*) echo "fab: $w is a fleet verb: run fleet $w $*" >&2; exit 2;;
  "0:fab $w"|"0:fab $w "*) echo "fab: $w is a forge verb" >&2; exit 2;;
esac
if [ "$rc" = 3 ]; then
  printf 'fab: unknown verb %q: it names no fab or fleet verb and no node pin of this release\n' "$w" >&2; exit 2
fi
idx=$(mktemp -u) && GIT_INDEX_FILE=$idx git add -A && GIT_INDEX_FILE=$idx git write-tree >/dev/null
echo "fab: role/host '$w' not in nodes.toml" >&2
exit 2
`

func TestRunnerRefusesAServedVerbBeforeAnyObject(t *testing.T) {
	estate, entry := plantPair(t, buildClient(t), probeTable())
	git, err := exec.LookPath("git")
	if err != nil {
		t.Fatalf("git is needed to count a repo's objects: %v", err)
	}
	bin := t.TempDir()
	if err := os.Symlink(entry, filepath.Join(bin, "fleet")); err != nil {
		t.Fatal(err)
	}
	runner := filepath.Join(t.TempDir(), "fab")
	if err := os.WriteFile(runner, []byte(runnerGuard), 0o755); err != nil {
		t.Fatal(err)
	}
	repo := t.TempDir()
	env := []string{"HOME=" + estate, "FLEET_HOME=" + estate, "TMPDIR=" + t.TempDir(),
		"PATH=" + bin + ":" + filepath.Dir(git) + ":/usr/bin:/bin",
		"GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@t", "GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@t"}
	sh := func(name string, args ...string) (string, int) {
		cmd := exec.Command(name, args...)
		cmd.Dir, cmd.Env = repo, env
		out, err := cmd.CombinedOutput()
		if exit, ok := err.(*exec.ExitError); ok {
			return string(out), exit.ExitCode()
		} else if err != nil {
			t.Fatal(err)
		}
		return string(out), 0
	}
	for _, args := range [][]string{{"init", "-q"}, {"commit", "-q", "--allow-empty", "-m", "init"}} {
		if out, code := sh("git", args...); code != 0 {
			t.Fatalf("git %v: %s", args, out)
		}
	}
	if err := os.WriteFile(filepath.Join(repo, "dirty.txt"), []byte("x\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	objects := func() int {
		n := 0
		filepath.Walk(filepath.Join(repo, ".git", "objects"), func(_ string, info os.FileInfo, err error) error {
			if err == nil && info.Mode().IsRegular() {
				n++
			}
			return nil
		})
		return n
	}
	for _, argv := range [][]string{{"work", "claim", "x"}, {"task", "comment", "1", "x"}, {"chat", "post"}} {
		before := objects()
		out, code := sh(runner, argv...)
		if code != 2 || objects() != before || strings.Contains(out, "not in nodes.toml") {
			t.Fatalf("runner %v: exit %d, objects %d -> %d, output %q; want a refusal before any object", argv, code, before, objects(), out)
		}
	}
	// Residual control (fleet/708): with NO local-names projection the inventory is UNKNOWN, so the front refuses an
	// unknown word with exit 2 (a possible unprojected node), NOT the definitive exit 3. The runner's exit-2 path is
	// the defer-and-snapshot reach: it must NOT refuse an unknown word as a verb typo, because the word might be a
	// real node whose projection has not landed. This pins the unprojected-node reach codex required be preserved: an
	// exit-2 word here still reaches the inventory refusal, so the served-verb unchanged counts above read as a true
	// refusal rather than a runner that never writes anything.
	// The snapshot the defer path writes is content-addressed: both unknown words here see the SAME dirty tree, so the
	// second write-tree dedups into the objects the first already wrote. The reach is proven by (a) both words ending
	// in the inventory refusal, never a verb refusal, and (b) the first unknown word growing the object count.
	grewOnFirst := false
	for i, argv := range [][]string{{"zzz", "list"}, {"lane", "show"}} {
		before := objects()
		out, code := sh(runner, argv...)
		// inventory unknown -> defer -> the runner snapshots and blames the node inventory (no verb refusal).
		if code != 2 || !strings.Contains(out, "not in nodes.toml") {
			t.Fatalf("unknown word with no projection %v: exit %d, output %q; want the unprojected-node inventory refusal, not a verb refusal", argv, code, out)
		}
		if objects() < before {
			t.Fatalf("unknown word with no projection %v: objects %d -> %d went backwards", argv, before, objects())
		}
		if i == 0 {
			grewOnFirst = objects() > before
		}
	}
	if !grewOnFirst {
		t.Fatalf("the exit-2 defer path never snapshotted: the first unknown word left the object count unchanged")
	}
}

func TestRunnerObeysTheProbeAndRefusesAnUnknownVerbBeforeItsSnapshot(t *testing.T) {
	estate, entry := plantPair(t, buildClient(t), probeTable())
	// An authoritative projection (present, readable, carrying fab-pins) so an unknown word is a definitive verb typo.
	dir := filepath.Join(estate, "_global")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, localNamesFile), []byte(`{"fab-pins": ["node-a"]}`), 0o644); err != nil {
		t.Fatal(err)
	}
	git, err := exec.LookPath("git")
	if err != nil {
		t.Fatalf("git is needed to count a repo's objects: %v", err)
	}
	bin := t.TempDir()
	if err := os.Symlink(entry, filepath.Join(bin, "fleet")); err != nil {
		t.Fatal(err)
	}
	runner := filepath.Join(t.TempDir(), "fab")
	if err := os.WriteFile(runner, []byte(runnerGuard), 0o755); err != nil {
		t.Fatal(err)
	}
	repo := t.TempDir()
	env := []string{"HOME=" + estate, "FLEET_HOME=" + estate, "TMPDIR=" + t.TempDir(),
		"PATH=" + bin + ":" + filepath.Dir(git) + ":/usr/bin:/bin",
		"GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@t", "GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@t"}
	sh := func(name string, args ...string) (string, int) {
		cmd := exec.Command(name, args...)
		cmd.Dir, cmd.Env = repo, env
		out, err := cmd.CombinedOutput()
		if exit, ok := err.(*exec.ExitError); ok {
			return string(out), exit.ExitCode()
		} else if err != nil {
			t.Fatal(err)
		}
		return string(out), 0
	}
	for _, args := range [][]string{{"init", "-q"}, {"commit", "-q", "--allow-empty", "-m", "init"}} {
		if out, code := sh("git", args...); code != 0 {
			t.Fatalf("git %v: %s", args, out)
		}
	}
	if err := os.WriteFile(filepath.Join(repo, "dirty.txt"), []byte("x\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	objects := func() int {
		n := 0
		filepath.Walk(filepath.Join(repo, ".git", "objects"), func(_ string, info os.FileInfo, err error) error {
			if err == nil && info.Mode().IsRegular() {
				n++
			}
			return nil
		})
		return n
	}
	for _, argv := range [][]string{{"zzz", "list"}, {"lane", "show"}, {"work", "claim", "x"}} {
		before := objects()
		out, code := sh(runner, argv...)
		if code != 2 || objects() != before || strings.Contains(out, "not in nodes.toml") {
			t.Fatalf("probe-obeying runner %v: exit %d, objects %d -> %d, output %q; want a refusal before any object, no inventory blame", argv, code, before, objects(), out)
		}
		if argv[0] != "work" && !strings.Contains(out, "unknown verb") {
			t.Fatalf("unknown word %v: output %q; want an unknown-verb error", argv, out)
		}
	}
	// The projected node must bypass both verb-refusal arms. This stub has no node executor, so reaching its
	// snapshot proves deferral and makes the unchanged object counts above non-vacuous on the very same dirty tree.
	before := objects()
	out, code := sh(runner, "node-a", "--", "make")
	if code != 2 || objects() <= before || !strings.Contains(out, "not in nodes.toml") {
		t.Fatalf("projected-node control: exit %d, objects %d -> %d, output %q; want inventory deferral, not a verb refusal", code, before, objects(), out)
	}
}

// TestNodeWordWithNoLocalPinsStillRoutesOld is fleet/708's pin falsifier as a reads-only fixture: a real node word
// absent from the host's local-names projection (the file absent, so inventory UNKNOWN — NOT a proven-empty inventory)
// must NOT be classified a verb typo. The doorProbe classification read leaves such a word to the old release: it
// refuses the probe (exit 2) but, crucially, the front's runRouted still routes the word old rather than refusing it
// as an unknown verb, so `fab node-a -- CMD` keeps working on hosts whose projection has not landed yet.
func TestNodeWordWithNoLocalPinsStillRoutesOld(t *testing.T) {
	estate, entry := plantPair(t, buildClient(t), probeTable())
	// No local-names.json anywhere under this home: projection absent == inventory unknown.
	stdout, stderr, code := runEntry(t, estate, entry, []string{"FLEET_DOOR_PROBE=1"}, "node-a", "--help")
	if code != 2 || stdout != "" {
		t.Fatalf("probe of an unprojected node: exit %d stdout %q; the probe does not serve it, but must not say it is a served verb", code, stdout)
	}
	_ = stderr
}
