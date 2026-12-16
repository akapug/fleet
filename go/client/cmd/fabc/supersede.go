package main

import (
	"crypto/sha256"
	"fmt"
	"strings"

	"github.com/akapug/fleet/client/internal/fabd"
)

// supersedeBranch is fabd/client.py supersede_branch: the branch a checkout is on, or "" on a detached HEAD or a shared
// branch. Soft: a submit hint never fails a submit.
func supersedeBranch(repoDir string) string {
	branch, err := fabd.Git(repoDir, "symbolic-ref", "-q", "--short", "HEAD")
	if err != nil || branch == "main" || branch == "master" {
		return ""
	}
	return branch
}

// supersedeKey is fabd/client.py supersede_key, spelled the same so either client's run of one question supersedes the
// other's: "<branch>|<hash of the run's whole question>" from a checkout on a branch. The question is the command words,
// the --ref as named and a --serves lane other than the branch's own, so only a newer push of the SAME question cancels
// its older queued run (fabd _supersede, task/12353; row 14468b80499b). --patch, the question's other field, is the
// Python client's alone (fabd/clientpick.py). Empty on a detached HEAD, a shared branch or no question.
func supersedeKey(repoDir string, question []string, ref, lane string) string {
	if len(question) == 0 {
		return ""
	}
	branch := supersedeBranch(repoDir)
	if branch == "" {
		return ""
	}
	words := append([]string{}, question...)
	if ref != "" {
		words = append(words, "\x01ref="+ref)
	}
	if lane != "" && lane != branch {
		words = append(words, "\x01lane="+lane)
	}
	sum := sha256.Sum256([]byte(strings.Join(words, "\x00")))
	return fmt.Sprintf("%s|%x", branch, sum[:8])
}
