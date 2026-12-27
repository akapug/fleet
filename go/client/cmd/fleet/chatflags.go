package main


import (
	"fmt"
	"maps"
	"os"
	"slices"
	"strings"
)

// chatFlags is one verb's flags: the name as it is read after its dashes, and whether it takes a value of its own.
type chatFlags map[string]bool

// transportFlags is what every chat verb reads on top of its own (domainFlags, main.go).
func transportFlags() chatFlags {
	return chatFlags{"sock": true, "key-file": true, "timeout": true}
}

// with grows known with more flags of the same verb.
func (known chatFlags) with(more chatFlags) chatFlags {
	out := chatFlags{}
	maps.Copy(out, known)
	maps.Copy(out, more)
	return out
}

// chatUnknownFlagLine is the one refusal for a flag `prog` does not read: the flag exactly as typed, the nearest flag it
// does read, and the whole set, so a seat that mistyped one word learns the words that exist.
func chatUnknownFlagLine(prog, word string, known chatFlags) string {
	name := strings.TrimLeft(strings.TrimLeft(word, "-"), "-")
	name, _, _ = strings.Cut(name, "=")
	var names []string
	for flagName, valued := range known {
		if valued {
			names = append(names, "--"+flagName+" VALUE")
		} else {
			names = append(names, "--"+flagName)
		}
	}
	slices.Sort(names)
	nearest, best := "", len(name)+1
	for flagName := range known {
		if d := flagDistance(name, flagName); d < best {
			nearest, best = "--"+flagName, d
		}
	}
	if nearest == "" {
		return fmt.Sprintf("%s: unknown flag %s; it takes %s\n", prog, word, strings.Join(names, ", "))
	}
	return fmt.Sprintf("%s: unknown flag %s; the nearest is %s; it takes %s\n", prog, word, nearest, strings.Join(names, ", "))
}

// chatRefuseUnknownFlag answers chatUnknownFlagLine and exits, before any call is sent: a refused flag does nothing.
func chatRefuseUnknownFlag(prog string, known chatFlags, args []string) {
	if word := unknownChatFlagWord(known, args); word != "" {
		fmt.Fprint(os.Stderr, chatUnknownFlagLine(prog, word, known))
		os.Exit(2)
	}
}

// unknownChatFlagWord is the first flag word in args this verb does not read, as the caller typed it, or "" when every
// flag word is one it reads (or the words are this verb's text).
func unknownChatFlagWord(known chatFlags, args []string) string {
	for i := 0; i < len(args); i++ {
		word := args[i]
		if word == "--" || !strings.HasPrefix(word, "-") {
			return "" // past `--`, or the body has begun: what follows is this verb's text
		}
		if word == "-" {
			continue // a lone dash is text
		}
		name, _, joined := strings.Cut(strings.TrimLeft(word, "-"), "=")
		if name == "" || (name[0] >= '0' && name[0] <= '9') {
			continue // a negative number is text
		}
		valued, ok := known[name]
		if !ok {
			return word
		}
		if valued && !joined && i+1 < len(args) {
			i++ // Go's flag package takes the next word as a valued flag's value, whatever it looks like
		}
	}
	return ""
}

// flagShaped says a word is a flag rather than text: a dash and then a letter, as fleetd reads it
// (rust/crates/fleetd-infra/src/argv/flag.rs flag_shaped). A lone dash, `--` and a negative number are text.
func flagShaped(word string) bool {
	name := strings.TrimLeft(word, "-")
	return name != "" && (name[0]|0x20) >= 'a' && (name[0]|0x20) <= 'z'
}

// flagDistance is the edit distance between two flag names, the measure of "nearest": `--room` is nearest to `--rom`,
// and `--zz-made-up` to nothing closer than every flag the verb has.
func flagDistance(a, b string) int {
	prev := make([]int, len(b)+1)
	for j := range prev {
		prev[j] = j
	}
	for i := 1; i <= len(a); i++ {
		cur := make([]int, len(b)+1)
		cur[0] = i
		for j := 1; j <= len(b); j++ {
			cost := 1
			if a[i-1] == b[j-1] {
				cost = 0
			}
			cur[j] = min(prev[j]+1, min(cur[j-1]+1, prev[j-1]+cost))
		}
		prev = cur
	}
	return prev[len(b)]
}
