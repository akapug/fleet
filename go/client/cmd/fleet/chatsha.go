// The padded-sha check, measured where it is free: in the caller's own checkout, by the process already running there.
// fleetd used to run up to eight git processes in the caller's tree inside each post and meld call (11-15: every `meld agree`
// carries a TIP); it now reads what this process found (client.shas) and runs none. Moved from fleetd/chatread/parts/shaguard.py
// (`tokens`, `_patch_tokens`, `_current_patch_ids`, `_nearest`, `findings`), whose laws stand: say only what was measured,
// 40-hex only, and every git trouble folds to silence.
package main

import (
	"bytes"
	"os"
	"os/exec"
	"regexp"
	"strings"
)

var (
	chatSha40      = regexp.MustCompile(`\b[0-9a-f]{40}\b`)
	chatPatchLabel = regexp.MustCompile(`(?i)\bpatch[- ]id\b`)
	chatSha40Whole = regexp.MustCompile(`\A[0-9a-f]{40}\z`)
)

// chatMeasureShas puts what this checkout says of the call's 40-hex tokens (its words and its body) into its client facts.
func chatMeasureShas(fields map[string]any, words []string) {
	if body, ok := fields["body"].(string); ok {
		words = append(append([]string{}, words...), body)
	}
	facts, ok := fields["client"].(map[string]any)
	if !ok {
		return
	}
	if shas := chatShaFindings(words...); shas != nil {
		facts["shas"] = shas
	}
}

// chatShaFindings is client.shas for the words this call sends: one entry per 40-hex token this checkout can't name, with the
// longest 12..7-char prefix of it that names a different object here. nil when no word holds a 40-hex token (nearly every call:
// no process starts) or no checkout holds this folder.
func chatShaFindings(words ...string) []map[string]any {
	return chatShaFindingsIn("", words...)
}

// chatShaFindingsIn is chatShaFindings measured in dir ("" is this folder).
func chatShaFindingsIn(dir string, words ...string) []map[string]any {
	text := strings.Join(words, "\n")
	var toks []string
	seen := map[string]bool{}
	for _, tok := range chatSha40.FindAllString(text, -1) {
		if !seen[tok] {
			seen[tok] = true
			toks = append(toks, tok)
		}
	}
	if len(toks) == 0 {
		return nil
	}
	if _, ok := chatGit(dir, nil, "rev-parse", "--git-dir"); !ok {
		return nil
	}
	labeled := map[string]bool{}
	for _, line := range strings.Split(text, "\n") {
		if chatPatchLabel.MatchString(line) {
			for _, tok := range chatSha40.FindAllString(line, -1) {
				labeled[tok] = true
			}
		}
	}
	verified := map[string]bool{}
	if len(labeled) > 0 {
		verified = chatCurrentPatchIDs(dir)
	}
	out := []map[string]any{}
	for _, tok := range toks {
		if labeled[tok] && verified[tok] {
			continue
		}
		if _, ok := chatGit(dir, nil, "cat-file", "-e", tok); ok {
			continue
		}
		finding := map[string]any{"token": tok, "prefix": nil, "real": nil}
		for n := 12; n > 6; n-- {
			if full, ok := chatGit(dir, nil, "rev-parse", "--verify", "--quiet", tok[:n]+"^{object}"); ok && full != "" {
				finding["prefix"], finding["real"] = tok[:n], full
				break
			}
		}
		out = append(out, finding)
	}
	return out
}

// chatGit runs git in dir: (trimmed stdout, true) on exit 0.
func chatGit(dir string, stdin []byte, args ...string) (string, bool) {
	out, ok := chatGitRaw(dir, stdin, args...)
	return strings.TrimSpace(string(out)), ok
}

// chatCurrentPatchIDs is the stable patch ids of this checkout's HEAD against its parent, its upstream and origin/HEAD.
func chatCurrentPatchIDs(dir string) map[string]bool {
	out := map[string]bool{}
	tip, ok := chatGit(dir, nil, "rev-parse", "--verify", "HEAD")
	if !ok || tip == "" {
		return out
	}
	var bases []string
	if parent, ok := chatGit(dir, nil, "rev-parse", "--verify", "HEAD^"); ok && parent != "" {
		bases = append(bases, parent)
	}
	for _, ref := range []string{"@{upstream}", "origin/HEAD"} {
		if up, ok := chatGit(dir, nil, "rev-parse", "--verify", ref); ok && up != "" {
			if base, ok := chatGit(dir, nil, "merge-base", tip, up); ok && base != "" && base != tip {
				bases = append(bases, base)
			}
		}
	}
	done := map[string]bool{}
	for _, base := range bases {
		if done[base] {
			continue
		}
		done[base] = true
		diff, ok := chatGitRaw(dir, nil, "diff", "--no-ext-diff", "--binary", base, tip, "--")
		if !ok || len(diff) == 0 {
			continue
		}
		got, ok := chatGitRaw(dir, diff, "patch-id", "--stable")
		if !ok {
			continue
		}
		lines := strings.Fields(strings.TrimSpace(string(got)))
		if len(lines) == 2 && chatSha40Whole.MatchString(lines[0]) {
			out[lines[0]] = true
		}
	}
	return out
}

func chatGitRaw(dir string, stdin []byte, args ...string) ([]byte, bool) {
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), "GIT_OPTIONAL_LOCKS=0")
	if stdin != nil {
		cmd.Stdin = bytes.NewReader(stdin)
	}
	out, err := cmd.Output()
	return out, err == nil
}
