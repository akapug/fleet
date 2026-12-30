package main

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/fabsettings"
)

func TestCatalogScannerParityAndErrors(t *testing.T) {
	dir := t.TempDir()
	write := func(rel, body string) string {
		p := filepath.Join(dir, rel)
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
		return p
	}

	// Single-file catalog with complex values, escaped key, and duplicate key (last wins).
	single := write("single.json", `{
		"schema": 1,
		"other": [1, -2.5, 3e+2, true, false, null, {"nested": "a\"b\\c\n\u0041"}],
		"keys": {
			"alpha.one": {"type": "int", "default": 1, "min": 0, "max": 10},
			"alpha.one": {"type": "int", "default": 7, "min": 0, "max": 10},
			"escaped\u002ekey": {"type": "text", "default": "ok", "empty_ok": false},
			"sample.code": {"type": "int", "default": 90, "min": 1, "max": 255}
		}
	}`)
	for key, wantSub := range map[string]string{
		"alpha.one":   `"default": 7`,
		"escaped.key": `"default": "ok"`,
		"sample.code": `"default": 90`,
	} {
		raw, err := fabsettings.CatalogEntry(single, key)
		if err != nil {
			t.Fatalf("CatalogEntry(%q): %v", key, err)
		}
		if !strings.Contains(string(raw), wantSub) {
			t.Fatalf("CatalogEntry(%q) = %s, want substring %q", key, raw, wantSub)
		}
	}
	if _, err := fabsettings.CatalogEntry(single, "missing.key"); err == nil {
		t.Fatal("expected error for missing key")
	}

	// Index with parts + glob: index overrides parts, earlier part overrides later part.
	idx := write("idx/fleetd/fab-defaults.json", `{
		"schema": 1,
		"keys": {"shared.idx": {"type": "text", "default": "from-index", "scope": "host"}},
		"parts": ["parts/01.json", "parts/glob-*.json"]
	}`)
	write("idx/fleetd/parts/01.json", `{"keys": {
		"shared.idx": {"type": "text", "default": "from-01", "scope": "host"},
		"shared.part": {"type": "text", "default": "from-01", "scope": "host"},
		"only.01": {"type": "int", "default": 42, "min": 0, "max": 100, "scope": "project"}
	}}`)
	write("idx/fleetd/parts/glob-a.json", `{"keys": {
		"shared.part": {"type": "text", "default": "from-glob-a", "scope": "host"},
		"only.glob": {"type": "bool", "default": true, "scope": "host"}
	}}`)

	for key, want := range map[string]string{
		"shared.idx":  "from-index",
		"shared.part": "from-01",
		"only.01":     "42",
		"only.glob":   "true",
	} {
		raw, err := fabsettings.CatalogEntry(idx, key)
		if err != nil || !strings.Contains(string(raw), want) {
			t.Fatalf("parts CatalogEntry(%q) = %s, %v; want %q", key, raw, err, want)
		}
	}

	// Reader exercises catalogKeys path with host + project overrides.
	fabHome := t.TempDir()
	if err := os.MkdirAll(filepath.Join(fabHome, "_global"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(fabHome, "demo"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(fabHome, "_global", "settings.json"), []byte(`{"only.01": 50}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(fabHome, "demo", "settings.json"), []byte(`{"only.01": 64}`), 0o644); err != nil {
		t.Fatal(err)
	}
	reader := fabsettings.New(filepath.Join(dir, "idx"), fabHome)
	val, err := reader.Setting("only.01", "demo")
	if err != nil || val.(json.Number).String() != "64" {
		t.Fatalf("Reader.Setting(only.01, demo) = %v (%v), want 64", val, err)
	}
	val, err = reader.Setting("shared.idx", "demo")
	if err != nil || val != "from-index" {
		t.Fatalf("Reader.Setting(shared.idx, demo) = %v (%v), want from-index", val, err)
	}

	// Null keys/parts and top-level null are valid JSON (missing key, no parse error).
	for name, body := range map[string]string{
		"null_root.json":  `null`,
		"null_keys.json":  `{"keys": null, "parts": null}`,
		"empty_obj.json":  `{}`,
		"empty_keys.json": `{"keys": {}, "parts": []}`,
	} {
		p := write("ok/"+name, body)
		_, err := fabsettings.CatalogEntry(p, "any.key")
		if err == nil || !strings.Contains(err.Error(), "ships no any.key") {
			t.Fatalf("%s: err = %v, want ships no any.key", name, err)
		}
	}

	// Malformed JSON must fail cleanly.
	for name, body := range map[string]string{
		"empty":          ``,
		"truncated":      `{"keys": {"a": 1`,
		"trailing":       `{"keys": {}} extra`,
		"trailing_comma": `{"keys": {"a": 1,}}`,
		"ctrl_char":      "{\"keys\": {\"a\": \"bad\nline\"}}",
		"bad_escape":     `{"keys": {"a": "\q"}}`,
		"bad_unicode":    `{"keys": {"a": "\u123z"}}`,
		"bad_num_zero":   `{"keys": {"a": 01}}`,
		"bad_num_dot":    `{"keys": {"a": 1.}}`,
		"bad_num_exp":    `{"keys": {"a": 1e}}`,
		"non_obj_root":   `[]`,
		"non_obj_keys":   `{"keys": []}`,
		"non_arr_parts":  `{"parts": "not-array"}`,
	} {
		p := write("bad/"+name+".json", body)
		_, err := fabsettings.CatalogEntry(p, "a")
		if err == nil || strings.Contains(err.Error(), "ships no") {
			t.Fatalf("malformed %s: err = %v, want parse error", name, err)
		}
	}
}

func TestPathResolverMatchesRealPath(t *testing.T) {
	base := t.TempDir()
	realDir := filepath.Join(base, "real")
	leafA := filepath.Join(realDir, "a")
	leafB := filepath.Join(realDir, "b")
	if err := os.MkdirAll(leafA, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(leafB, 0o755); err != nil {
		t.Fatal(err)
	}
	symParent := filepath.Join(base, "sym-parent")
	if err := os.Symlink(realDir, symParent); err != nil {
		t.Fatal(err)
	}
	symLeaf := filepath.Join(realDir, "sym-leaf")
	if err := os.Symlink(leafB, symLeaf); err != nil {
		t.Fatal(err)
	}
	dangling := filepath.Join(realDir, "dangling")
	if err := os.Symlink(filepath.Join(base, "does-not-exist"), dangling); err != nil {
		t.Fatal(err)
	}

	resolver := fabd.NewPathResolver()
	cases := []string{
		leafA,
		leafB,
		filepath.Join(symParent, "a"),
		filepath.Join(symParent, "sym-leaf"),
		symLeaf,
		filepath.Join(realDir, "missing"),
		filepath.Join(symParent, "missing"),
		filepath.Join(base, "missing-dir", "child"),
		dangling,
	}
	for _, p := range cases {
		want := fabd.RealPath(p)
		got := resolver.Real(p)
		if got != want {
			t.Errorf("PathResolver.Real(%q) = %q, want %q", p, got, want)
		}
	}
}

func TestGitTopLevelMatchesGit(t *testing.T) {
	gitBin, err := exec.LookPath("git")
	if err != nil {
		t.Skip("no git")
	}
	runGit := func(dir string, args ...string) string {
		t.Helper()
		cmd := exec.Command(gitBin, append([]string{"-C", dir}, args...)...)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v in %s: %v\n%s", args, dir, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	// Unset git override env vars so git and the fast path both run cleanly.
	for _, name := range fabd.GitOverrideEnv {
		if orig, had := os.LookupEnv(name); had {
			if err := os.Unsetenv(name); err != nil {
				t.Fatal(err)
			}
			n, v := name, orig
			t.Cleanup(func() { _ = os.Setenv(n, v) })
		}
	}

	root := t.TempDir()
	repo := filepath.Join(root, "repo")
	sub := filepath.Join(repo, "a", "b")
	if err := os.MkdirAll(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	runGit(repo, "init", "-q")
	runGit(repo, "config", "user.name", "test")
	runGit(repo, "config", "user.email", "test@example.invalid")
	if err := os.WriteFile(filepath.Join(repo, "f.txt"), []byte("hi\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit(repo, "add", "f.txt")
	runGit(repo, "commit", "-qm", "init")

	wt := filepath.Join(root, "wt-1")
	runGit(repo, "worktree", "add", "-q", "-b", "wt-branch", wt)
	wtSub := filepath.Join(wt, "nested")
	if err := os.MkdirAll(wtSub, 0o755); err != nil {
		t.Fatal(err)
	}

	symRepo := filepath.Join(root, "sym-repo")
	if err := os.Symlink(repo, symRepo); err != nil {
		t.Fatal(err)
	}
	symSub := filepath.Join(root, "sym-sub")
	if err := os.Symlink(sub, symSub); err != nil {
		t.Fatal(err)
	}

	// Bare repo nested inside a working tree must NOT match the enclosing working tree.
	nestedBare := filepath.Join(repo, "nested-bare.git")
	if err := os.MkdirAll(nestedBare, 0o755); err != nil {
		t.Fatal(err)
	}
	runGit(nestedBare, "init", "--bare", "-q")

	outside := t.TempDir()

	// Fast-path hits (ok == true) must match real git output exactly.
	for _, dir := range []string{repo, sub, wt, wtSub, symRepo, symSub} {
		got, ok := fabd.GitTopLevel(dir)
		if !ok {
			t.Fatalf("fabd.GitTopLevel(%q) fell back unexpectedly", dir)
		}
		out, gerr := exec.Command(gitBin, "-C", dir, "rev-parse", "--show-toplevel").Output()
		want := ""
		if gerr == nil {
			want = strings.TrimSpace(string(out))
		}
		if got != want {
			t.Errorf("fabd.GitTopLevel(%q) = %q, want %q", dir, got, want)
		}
	}
	// Outside any repo: fast path (or mount-crossing fallback) and repoOf must return empty.
	if got, ok := fabd.GitTopLevel(outside); ok && got != "" {
		t.Errorf("fabd.GitTopLevel(%q) = %q, want empty", outside, got)
	}
	if got := fabd.RepoOf([]string{"--repo", outside}); got != "" {
		t.Errorf("fabd.RepoOf(%q) = %q, want empty", outside, got)
	}

	// Special cases must fall back (ok == false) and repoOf still matches git.
	for _, dir := range []string{filepath.Join(repo, ".git"), nestedBare} {
		if _, ok := fabd.GitTopLevel(dir); ok {
			t.Errorf("fabd.GitTopLevel(%q) returned ok=true, want fallback", dir)
		}
		if got := fabd.RepoOf([]string{"--repo", dir}); got != "" {
			t.Errorf("fabd.RepoOf(%q) = %q, want empty", dir, got)
		}
	}

	// GIT_DIR override forces fallback.
	t.Setenv("GIT_DIR", filepath.Join(repo, ".git"))
	if _, ok := fabd.GitTopLevel(repo); ok {
		t.Error("gitTopLevel with GIT_DIR set returned ok=true, want fallback")
	}
}

func TestProjectOfAndReadRootLazy(t *testing.T) {
	gitBin, err := exec.LookPath("git")
	if err != nil {
		t.Skip("no git")
	}
	home := t.TempDir()
	tree := t.TempDir()
	catalog := `{"keys": {
		"fabd.client_root": {"type": "text", "scope": "project", "default": "", "empty_ok": true},
		"fabd.box_client_root": {"type": "text", "scope": "host", "default": "", "empty_ok": true}
	}}`
	if err := os.MkdirAll(filepath.Join(tree, "fleetd"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(tree, "fleetd", "fab-defaults.json"), []byte(catalog), 0o644); err != nil {
		t.Fatal(err)
	}

	reposDir := t.TempDir()
	mainRepo := filepath.Join(reposDir, "main-proj")
	if err := os.MkdirAll(mainRepo, 0o755); err != nil {
		t.Fatal(err)
	}
	if out, err := exec.Command(gitBin, "-C", mainRepo, "init", "-q").CombinedOutput(); err != nil {
		t.Fatalf("git init: %v %s", err, out)
	}
	if out, err := exec.Command(gitBin, "-C", mainRepo, "config", "user.name", "test").CombinedOutput(); err != nil {
		t.Fatalf("git config: %v %s", err, out)
	}
	if out, err := exec.Command(gitBin, "-C", mainRepo, "config", "user.email", "test@example.invalid").CombinedOutput(); err != nil {
		t.Fatalf("git config: %v %s", err, out)
	}
	if err := os.WriteFile(filepath.Join(mainRepo, "a.txt"), []byte("x\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if out, err := exec.Command(gitBin, "-C", mainRepo, "add", "a.txt").CombinedOutput(); err != nil {
		t.Fatalf("git add: %v %s", err, out)
	}
	if out, err := exec.Command(gitBin, "-C", mainRepo, "commit", "-qm", "init").CombinedOutput(); err != nil {
		t.Fatalf("git commit: %v %s", err, out)
	}
	wt := filepath.Join(reposDir, "wt-proj")
	if out, err := exec.Command(gitBin, "-C", mainRepo, "worktree", "add", "-q", "-b", "wt", wt).CombinedOutput(); err != nil {
		t.Fatalf("git worktree: %v %s", err, out)
	}

	reg := map[string]any{
		"projects": map[string]any{
			"alpha":     map[string]any{"name": "alpha", "path": filepath.Join(reposDir, "absent-alpha"), "kind": "git"},
			"main-proj": map[string]any{"name": "main-proj", "path": mainRepo, "kind": "git"},
			"zeta":      map[string]any{"name": "zeta", "path": filepath.Join(reposDir, "absent-zeta"), "kind": "git"},
		},
	}
	rawReg, _ := json.Marshal(reg)
	regPath := filepath.Join(home, "_global", "registry.json")
	if err := os.MkdirAll(filepath.Dir(regPath), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(regPath, rawReg, 0o644); err != nil {
		t.Fatal(err)
	}

	s := &fabd.RouteState{Tree: tree, FabHome: home, Registry: regPath}
	if got, err := s.ProjectOf(mainRepo); err != nil || got != "main-proj" {
		t.Fatalf("ProjectOf(mainRepo) = %q, %v; want main-proj", got, err)
	}
	if got, err := s.ProjectOf(wt); err != nil || got != "main-proj" {
		t.Fatalf("ProjectOf(wt) = %q, %v; want main-proj", got, err)
	}

	// ReadRoot prefers own > box > EnrolledRoots.
	enrolled := filepath.Join(home, "other", "fabd-client")
	box := filepath.Join(home, "_global", "fabd-client")
	own := filepath.Join(home, "main-proj", "fabd-client")
	plant := func(dir string) {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "fabd-client.json"), []byte(`{"socket":"/s"}`), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	plant(enrolled)
	if got, err := s.ReadRoot("main-proj"); err != nil || got != enrolled {
		t.Fatalf("ReadRoot fallback = %q, %v; want %q", got, err, enrolled)
	}
	plant(box)
	if got, err := s.ReadRoot("main-proj"); err != nil || got != box {
		t.Fatalf("ReadRoot box = %q, %v; want %q", got, err, box)
	}
	plant(own)
	if got, err := s.ReadRoot("main-proj"); err != nil || got != own {
		t.Fatalf("ReadRoot own = %q, %v; want %q", got, err, own)
	}
}
