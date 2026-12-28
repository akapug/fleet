package main

import (
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
)

// inputDirHint is one line for `fab test --input PATH -- sh -c "python3 $FAB_INPUT_DIR/measure.py"`: in double quotes the
// caller's shell fills the variable in, with nothing or with its own job's folder (here), so the job is sent
// "/measure.py". It speaks only when the word names a file PATH really carries; the job is sent as it stands.
func inputDirHint(args []string, here string) string {
	at := slices.Index(args, "--")
	if at < 0 {
		return ""
	}
	input := ""
	for i, word := range args[:at] {
		if value, ok := strings.CutPrefix(word, "--input="); ok {
			input = value
		} else if word == "--input" && i+1 < at {
			input = args[i+1]
		}
	}
	info, err := os.Stat(input)
	if input == "" || err != nil {
		return ""
	}
	carries := func(path string) bool {
		first, _, _ := strings.Cut(path, "/")
		if first == "" {
			return false
		}
		if !info.IsDir() {
			return first == filepath.Base(input)
		}
		_, err := os.Lstat(filepath.Join(input, first))
		return err == nil
	}
	for _, text := range args[at+1:] {
		// Text that still holds the variable's name was not filled in by the caller's shell: "$FAB_INPUT_DIR"/x.sh.
		if strings.Contains(text, "FAB_INPUT_DIR") {
			continue
		}
		for _, word := range strings.FieldsFunc(text, func(r rune) bool { return strings.ContainsRune(" \t\n\"';|&()<>=", r) }) {
			rest, ok := strings.CutPrefix(word, here+"/")
			if !ok || !carries(rest) {
				continue
			}
			if _, err := os.Lstat(word); here == "" && err == nil {
				continue // a real path of this machine
			}
			return fmt.Sprintf("fab: the command says %s: your shell filled in FAB_INPUT_DIR before the job was sent. Write the variable in single quotes: sh -c '... \"$FAB_INPUT_DIR/%s\"'", word, rest)
		}
	}
	return ""
}
