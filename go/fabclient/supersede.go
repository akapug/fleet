package fabclient

import (
	"crypto/sha256"
	"fmt"
	"strconv"
	"unicode"
)

const maxSupersedeBranchBytes = 512 - 17

// SupersedeBranch returns the branch a checkout is on, or "" on a detached HEAD or shared branch
// (main/master). Soft: a submit hint never fails a submit.
func SupersedeBranch(repoDir string) string {
	branch, err := Git(repoDir, "symbolic-ref", "-q", "--short", "HEAD")
	if err != nil || branch == "main" || branch == "master" {
		return ""
	}
	return branch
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
