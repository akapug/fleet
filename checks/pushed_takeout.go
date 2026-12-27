package main

import (
	"slices"
	"strings"
)

// takeOuts is each outgoing commit that only takes one commit out again, against that commit: what it adds is what
// that one took away from a tree the remote holds, so refusing it takes nothing back and shuts the way out of
// main. The commit's own "This reverts commit" line only says which one to try. The proof is the objects: one
// parent, the named commit under it and not outgoing itself, and the tree exactly that parent with exactly that
// commit reversed against its first parent. A line more, a clash or a git that fails is no proof, and the commit
// is judged like any other. What it says of itself is judged either way.
func takeOuts(root string, words []pushedWord) map[string]string {
	outgoing := map[string]bool{}
	for _, w := range words {
		outgoing[w.object] = true
	}
	out := map[string]string{}
	for _, w := range words {
		if w.field != "commit message" {
			continue
		}
		for _, line := range strings.Split(w.text, "\n") {
			rest, says := strings.CutPrefix(line, "This reverts commit ")
			end := strings.IndexAny(rest, ".,")
			if !says || end < 0 {
				continue
			}
			if gone := rest[:end]; (len(gone) == 40 || len(gone) == 64) && isHex(gone) && !outgoing[gone] && takesOut(root, w.object, gone) {
				out[w.object] = gone
			}
		}
	}
	return out
}

// unquote leaves out of a take-out's message the title it quotes from the commit it takes out: those words are on main
// already, and only what the engine or the asker adds is judged.
func unquote(root string, words []pushedWord, undone map[string]string) {
	for i, w := range words {
		gone := undone[w.object]
		if gone == "" || w.field != "commit message" {
			continue
		}
		title, err := git(root, "log", "-1", "--no-show-signature", "--format=%B", gone, "--")
		title, _, _ = strings.Cut(title, "\n")
		if rest, quotes := strings.CutPrefix(w.text, "take out: "+title); err == nil && title != "" && quotes && (rest == "" || rest[0] == '\n') {
			words[i].text = "take out:" + rest
		}
	}
}

func takesOut(root, commit, gone string) bool {
	said, err := git(root, "log", "-1", "--no-show-signature", "--format=%T %P", commit, "--")
	ids := strings.Fields(said)
	if err != nil || len(ids) != 2 {
		return false
	}
	tree, parent := ids[0], ids[1]
	if _, err := git(root, "merge-base", "--is-ancestor", gone, parent); err != nil {
		return false
	}
	reversed, err := git(root, "merge-tree", "--write-tree", "--merge-base="+gone, parent, gone+"^1")
	return err == nil && slices.Equal(strings.Fields(reversed), []string{tree})
}
