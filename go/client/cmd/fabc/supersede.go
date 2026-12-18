package main

import (
	"crypto/sha256"
	"fmt"
	"strings"

	"github.com/akapug/fleet/client/internal/fabd"
)

func supersedeBranch(repoDir string) string {
	branch, err := fabd.Git(repoDir, "symbolic-ref", "-q", "--short", "HEAD")
	if err != nil || branch == "main" || branch == "master" {
		return ""
	}
	return branch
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
