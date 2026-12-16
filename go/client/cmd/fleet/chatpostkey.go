package main

import (
	"fmt"
	"regexp"
	"strings"
)

var chatOperationKey = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._:/-]{0,255}$`)

// chatPostKey removes one leading --idempotency-key without interpreting body
// text. The authenticated server binds the caller and key to the original row;
// the CLI never treats a random row id or an old handler as equivalent custody.
func chatPostKey(args []string, valued map[string]bool) ([]string, string, error) {
	var out []string
	key := ""
	for i := 0; i < len(args); i++ {
		word := args[i]
		if word == "--" || !strings.HasPrefix(word, "-") {
			out = append(out, args[i:]...)
			break
		}
		if word == "--idempotency-key" {
			if key != "" || i+1 >= len(args) || !chatOperationKey.MatchString(args[i+1]) {
				return nil, "", fmt.Errorf("fleet chat: --idempotency-key needs one 1..256 character ASCII operation key")
			}
			key = args[i+1]
			i++
			continue
		}
		out = append(out, word)
		if valued[word] && i+1 < len(args) {
			i++
			out = append(out, args[i])
		}
	}
	return out, key, nil
}
