package fabd

import (
	"crypto/sha256"
	"errors"
	"fmt"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"unicode"
)

// fabd takes a lane name and a supersede key of at most this many bytes; the key is the branch, a bar and 16 hex digits.
const (
	maxLaneBytes            = 512
	maxSupersedeBranchBytes = maxLaneBytes - 17
)

// branchCache holds the branch a checkout is on, read once per folder for the life of the process. One
// submit asks for it three times (SupersedeKey, and LaneHead and ServesWords through SubmitLane); every
// ask after the first reuses the answer, so a submit starts `git symbolic-ref` once, not three times.
// Keyed by the absolute folder path so two spellings of one checkout share the one answer.
var branchCache sync.Map // repoDir (abs) -> branch (string)

// ResetBranchCache clears the branch cache. Test-only: a test that switches branches in the same folder
// must reset the cache, since a real submit never does (one submit = one process = one branch state).
func ResetBranchCache() {
	branchCache.Range(func(key, _ any) bool {
		branchCache.Delete(key)
		return true
	})
}

func SupersedeBranch(repoDir string) string {
	key := repoDir
	if abs, err := filepath.Abs(repoDir); err == nil {
		key = abs
	}
	if cached, ok := branchCache.Load(key); ok {
		return cached.(string)
	}
	branch, err := Git(repoDir, "symbolic-ref", "-q", "--short", "HEAD")
	if err != nil || branch == "main" || branch == "master" {
		branch = ""
	}
	branchCache.Store(key, branch)
	return branch
}

// SubmitLane says which lane a submit is for, and the ref it stands at: the checkout's own branch, or with --ref the branch that
// ref names, here or on a remote. A room tests other branches than the one it has checked out, so a bare commit has the one
// branch whose head it is (branchAt), never the checkout's: tips of several lanes sent from one room are not one lane's.
func SubmitLane(repoDir, ref string) (lane, full string) {
	if ref != "" {
		if strings.HasPrefix(ref, "-") {
			return "", ""
		}
		named, err := Git(repoDir, "rev-parse", "--symbolic-full-name", ref)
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
	if lane = SupersedeBranch(repoDir); lane == "" {
		return "", ""
	}
	return lane, "refs/heads/" + lane
}

// branchAt returns the branch whose head commit is, and its ref, this repository's own before a remote's; none where no
// branch or more than one name stands there, main's included: a lane with no commit of its own is main.
func branchAt(repoDir, commit string) (lane, full string) {
	out, err := Git(repoDir, "for-each-ref", "--points-at", commit+"^{commit}", "--format=%(refname)", "refs/heads", "refs/remotes")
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

// LaneHead says where the submit's lane and main stand: {lane, head, trunk}, or nil when it has no lane (SubmitLane).
// fabd holds commits and no branch names, so this is how it knows that a job still in line tests a commit its lane or main
// moved past. Soft, as SupersedeBranch is.
func LaneHead(repoDir, ref string) map[string]any {
	branch, full := SubmitLane(repoDir, ref)
	if branch == "" || len(branch) > maxLaneBytes || strings.ContainsFunc(branch, unicode.IsControl) {
		return nil
	}
	out, err := Git(repoDir, append([]string{"for-each-ref", "--format=%(refname) %(objectname)", full}, trunkRefs...)...)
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

func SupersedeKey(repoDir string, question []string, ref, lane, patchDigest string, inputDigests ...string) string {
	if len(question) == 0 {
		return ""
	}
	branch := SupersedeBranch(repoDir)
	if branch == "" || len(branch) > maxSupersedeBranchBytes {
		return ""
	}
	for _, r := range branch {
		if unicode.IsControl(r) {
			return ""
		}
	}
	h := sha256.New()
	writePart := func(tag, val string) {
		fmt.Fprintf(h, "%s:%d:", tag, len(val))
		h.Write([]byte(val))
		h.Write([]byte{0})
	}
	writePart("qlen", strconv.Itoa(len(question)))
	for _, w := range question {
		writePart("q", w)
	}
	if ref != "" {
		writePart("ref", ref)
	}
	if lane != "" && lane != branch {
		writePart("lane", lane)
	}
	if patchDigest != "" {
		writePart("patch", patchDigest)
	}
	for _, digest := range inputDigests {
		if digest != "" {
			writePart("input", digest)
		}
	}
	sum := h.Sum(nil)
	return fmt.Sprintf("%s|%x", branch, sum[:8])
}

func ServesWords(words []string, repoDir, ref string) (map[string]any, error) {
	out := map[string]any{}
	land := map[string]any{}
	for _, word := range words {
		name, value, found := strings.Cut(word, "=")
		if !found || name == "" || value == "" {
			return nil, errors.New("fab: --serves needs NAME=VALUE")
		}
		if field, ok := strings.CutPrefix(name, "land_"); ok && (field == "base" || field == "head") {
			land[field] = value
		} else {
			out[name] = value
		}
	}
	if len(land) == 1 {
		return nil, errors.New("fab: --serves land_base and --serves land_head are one pair: name both")
	}
	if len(land) == 2 {
		out["land"] = land
	}
	for name, value := range Caller() {
		if _, named := out[name]; !named {
			out[name] = value
		}
	}
	if _, named := out["lane"]; !named {
		if lane, _ := SubmitLane(repoDir, ref); lane != "" {
			out["lane"] = lane
		}
	}
	if len(out) == 0 {
		return nil, nil
	}
	return out, nil
}
