package main

import "testing"

// mirrorName is fabd/mirror.py mirror_name, which the readers' resolve keeps: the expected hashes are sha256sum's of
// each URL, the names Python's re.sub/re.split arms give (a trailing slash and .git dropped, the last / or : part kept,
// unsafe runes dashed, an empty part "repo"). tests/fabd/test_mirror_native.py reads a mirror this writer made through
// fab mirror status.
func TestMirrorNameIsPythonsMirrorName(t *testing.T) {
	for url, want := range map[string]string{
		"https://github.com/a/b.git/": "b-84d3a9d597",
		"git@host:team/my repo.git":   "my-repo-329c409e44",
		"file:///x/y":                 "y-b391b0f0cb",
		"weird:":                      "repo-40f2023060",
	} {
		if got := mirrorName(url); got != want {
			t.Errorf("mirrorName(%q) = %q, want %q", url, got, want)
		}
	}
}

// mirrorShellQuote is shlex.quote: the hook's refusal text is one quoted word.
func TestMirrorShellQuoteIsShlexQuote(t *testing.T) {
	for in, want := range map[string]string{
		"":             "''",
		"refs/heads/x": "refs/heads/x",
		"a b":          "'a b'",
		"it's":         `'it'"'"'s'`,
	} {
		if got := mirrorShellQuote(in); got != want {
			t.Errorf("mirrorShellQuote(%q) = %q, want %q", in, got, want)
		}
	}
}

// Only ensure is served here; every other fab mirror word and fab src stay fabd/mirror.py's (execPython).
func TestMirrorTakeIsPythonsTake(t *testing.T) {
	value, rest, why := mirrorTake([]string{"--all", "--repo", "r", "x"}, "--repo")
	if value == nil || *value != "r" || len(rest) != 2 || rest[0] != "--all" || rest[1] != "x" || why != "" {
		t.Errorf("take: %v %v %q", value, rest, why)
	}
	if _, _, why := mirrorTake([]string{"--repo", "--all"}, "--repo"); why != "--repo takes a value" {
		t.Errorf("a flag as the value: %q", why)
	}
	if value, rest, why := mirrorTake([]string{"--all"}, "--repo"); value != nil || len(rest) != 1 || why != "" {
		t.Errorf("absent: %v %v %q", value, rest, why)
	}
}
