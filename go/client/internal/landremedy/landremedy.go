// Package landremedy is the one next step a land refusal prints, for the refusals the Go land client
// makes itself, read from the same table the land door reads (land/remedies.json, land/remedy.py).
// remedies.json here is that table byte for byte, since go:embed reads only inside the client module;
// tests/test_handoff_next.py fails when the two differ, and on a code this client refuses with that
// has no row.
package landremedy

import (
	_ "embed"
	"encoding/json"
	"strings"
)

//go:embed remedies.json
var raw []byte

// Join is how a refusal's words and its one next step are joined (land/remedy.py JOIN).
const Join = "; next: "

var table = func() map[string]string {
	rows := map[string]string{}
	if err := json.Unmarshal(raw, &rows); err != nil {
		panic("landremedy: remedies.json does not parse: " + err.Error())
	}
	delete(rows, "_")
	return rows
}()

// Next is the next step for code, or "" for a code with no row. Its two fields are land/remedy.py's.
func Next(code, tip, targetRef string) string {
	text, ok := table[code]
	if !ok {
		return ""
	}
	if tip == "" {
		tip = "TIP"
	}
	if targetRef == "" {
		targetRef = "the land target"
	}
	return strings.NewReplacer("%(tip)s", tip, "%(target_ref)s", targetRef, "%%", "%").Replace(text)
}

// Attach is a refusal's words followed by its one next step, as the door prints them.
func Attach(code, words, tip, targetRef string) string {
	step := Next(code, tip, targetRef)
	if step == "" || strings.Contains(words, Join) {
		return words
	}
	return words + Join + step
}
