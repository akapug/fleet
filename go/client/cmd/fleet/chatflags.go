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

// unknownFlagWays maps a verb and a flag word to the way on, for words that name no flag this client reads but that
// agents bring to it (`fleet chat read --unread`, `--from`): the call that does it. It stands before "it takes ...".
var unknownFlagWays = map[string]string{
	"fleet chat read --unread": "your unread rows are `fleet chat read --dm`",
	"fleet chat read --from":   "rows of one seat are `fleet chat search WORDS --seat SEAT`",
}

// chatUnknownFlagLine is the one refusal for a flag `prog` does not read: the flag exactly as typed, the way on where
// the verb has one for this word, and the whole set, so a seat that mistyped one word learns the words that exist.
// The nearest flag the verb does read is named only when one is near (flagIsNear); a flag far from every other gets
// none, never a false one.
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
	takes := "it takes " + strings.Join(names, ", ")
	if way, ok := unknownFlagWays[prog+" --"+name]; ok {
		return fmt.Sprintf("%s: unknown flag %s; %s; %s\n", prog, word, way, takes)
	}
	if nearest := nearestFlag(name, known); nearest != "" {
		return fmt.Sprintf("%s: unknown flag %s; the nearest is %s; %s\n", prog, word, nearest, takes)
	}
	return fmt.Sprintf("%s: unknown flag %s; %s\n", prog, word, takes)
}

// nearestFlag names the flag of known that is nearest to the typed name, or "" when none is near. A beginning beats
// distance; two alike: by the alphabet (known is a map, so without this the choice changes from call to call).
func nearestFlag(name string, known chatFlags) string {
	if name == "" {
		return "" // "--" and "-" are text, as unknownChatFlagWord has it
	}
	bestName, bestBeginning, bestDistance := "", false, 0
	for flag := range known {
		if !flagIsNear(name, flag) {
			continue
		}
		beginning := strings.HasPrefix(name, flag) || strings.HasPrefix(flag, name)
		d := flagDistance(name, flag)
		if bestName == "" || (beginning && !bestBeginning) ||
			(beginning == bestBeginning && (d < bestDistance || (d == bestDistance && flag < bestName))) {
			bestName, bestBeginning, bestDistance = flag, beginning, d
		}
	}
	if bestName == "" {
		return ""
	}
	return "--" + bestName
}

// flagIsNear tells whether a typed flag name is near a flag the verb reads: one is the beginning of the other, or the
// edit distance is at most a third of the typed name's length, at least 1. A one-letter flag is near only by beginning.
func flagIsNear(name, flag string) bool {
	if strings.HasPrefix(name, flag) || strings.HasPrefix(flag, name) {
		return true
	}
	if len(name) < 2 {
		return false
	}
	return flagDistance(name, flag) <= max(1, len(name)/3)
}

// chatRefuseUnknownFlag answers chatUnknownFlagLine and exits, before any call is sent: a refused flag does nothing.
func chatRefuseUnknownFlag(prog string, known chatFlags, args []string) {
	if word := unknownChatFlagWord(known, args); word != "" {
		runFrontsClient()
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
