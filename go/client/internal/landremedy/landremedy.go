package landremedy

import (
	_ "embed"
	"encoding/json"
	"strings"
)

//go:embed remedies.json
var raw []byte

const Join = "; next: "

var table = func() map[string]string {
	rows := map[string]string{}
	if err := json.Unmarshal(raw, &rows); err != nil {
		panic("landremedy: remedies.json does not parse: " + err.Error())
	}
	delete(rows, "_")
	return rows
}()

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
