package main

import (
	"crypto/sha256"
	"fmt"
	"strings"
	"unicode"

	"github.com/akapug/fleet/client/internal/fabd"
)

func supersedeBranch(repoDir string) string {
	branch, err := fabd.Git(repoDir, "symbolic-ref", "-q", "--short", "HEAD")
	if err != nil || branch == "main" || branch == "master" {
		return ""
	}
	return branch
}

// submitLane says which lane a submit is for, and the ref it stands at: the checkout's own branch, or with --ref the branch that
// ref names, here or on a remote. A room tests other branches than the one it has checked out, so a bare commit has the one
// branch whose head it is (branchAt), never the checkout's: tips of several lanes sent from one room are not one lane's.
func submitLane(repoDir, ref string) (lane, full string) {
	if ref != "" {
		if strings.HasPrefix(ref, "-") {
			return "", ""
		}
		named, err := fabd.Git(repoDir, "rev-parse", "--symbolic-full-name", ref)
		if err != nil {
			return "", ""
		}
		if rest, ok := strings.CutPrefix(named, "refs/remotes/"); ok {
			_, lane, _ = strings.Cut(rest, "/")
		} else {
			lane, _ = strings.CutPrefix(named, "refs/heads/")
		}
		if named != "" && named != "HEAD" {
			if lane == named || lane == "main" || lane == "master" {
				return "", ""
			}
			return lane, named
		}
		return branchAt(repoDir, ref)
	}
	if lane = supersedeBranch(repoDir); lane == "" {
		return "", ""
	}
	return lane, "refs/heads/" + lane
}

// branchAt returns the branch whose head commit is, and its ref, this repository's own before a remote's; none where no
// branch or more than one name stands there, main's included: a lane with no commit of its own is main.
func branchAt(repoDir, commit string) (lane, full string) {
	out, err := fabd.Git(repoDir, "for-each-ref", "--points-at", commit+"^{commit}", "--format=%(refname)", "refs/heads", "refs/remotes")
	if err != nil {
		return "", ""
	}
	for _, at := range strings.Fields(out) {
		name, local := strings.CutPrefix(at, "refs/heads/")
		if !local {
			if _, name, _ = strings.Cut(strings.TrimPrefix(at, "refs/remotes/"), "/"); name == "HEAD" {
				continue
			}
		}
		if name == "main" || name == "master" || lane != "" && lane != name {
			return "", ""
		}
		if lane == "" {
			lane, full = name, at
		}
	}
	return lane, full
}

// trunkRefs are main's names in a checkout, the remote's own first: a local main is often behind it.
// Not origin/HEAD: a clone of a lane's checkout has the lane there.
var trunkRefs = []string{"refs/remotes/origin/main", "refs/remotes/origin/master", "refs/heads/main", "refs/heads/master"}

// laneHead says where the submit's lane and main stand: {lane, head, trunk}, or nil when it has no lane (submitLane).
// fabd holds commits and no branch names, so this is how it knows that a job still in line tests a commit its lane or main
// moved past (dispatch.overtaken_after_min). Soft, as supersedeBranch is.
func laneHead(repoDir, ref string) map[string]any {
	branch, full := submitLane(repoDir, ref)
	if branch == "" || len(branch) > 512 || strings.ContainsFunc(branch, unicode.IsControl) {
		return nil
	}
	out, err := fabd.Git(repoDir, append([]string{"for-each-ref", "--format=%(refname) %(objectname)", full}, trunkRefs...)...)
	if err != nil {
		return nil
	}
	at := map[string]string{}
	for _, line := range strings.Split(out, "\n") {
		if ref, sha, ok := strings.Cut(line, " "); ok {
			at[ref] = sha
		}
	}
	head := at[full]
	if head == "" {
		return nil
	}
	said := map[string]any{"lane": branch, "head": head}
	for _, ref := range trunkRefs {
		if at[ref] != "" {
			said["trunk"] = at[ref]
			break
		}
	}
	return said
}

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
