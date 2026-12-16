package commandhelp

// Help is a local read. Never resolve its settings through an authenticated
// service: the flat override is the same fleet-owned file both fronts read.
import (
	_ "embed"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"unicode/utf8"

	"github.com/akapug/fleet/client/internal/envhome"
)

// The subset of fleetd/defaults.json used before a front has a connection.
// TestHelpDefaultsMatchCatalog holds the two representations together.
//
//go:embed help-settings.json
var helpSettings []byte

type Budget struct {
	Bytes int `json:"bytes"`
	Lines int `json:"lines"`
}

type Measurement struct {
	Bytes int `json:"bytes"`
	Lines int `json:"lines"`
}

func Measure(page string) Measurement {
	lines := strings.Count(page, "\n")
	if page != "" && !strings.HasSuffix(page, "\n") {
		lines++
	}
	return Measurement{len(page), lines}
}

func DefaultBudget() Budget {
	var values map[string]int
	if err := json.Unmarshal(helpSettings, &values); err != nil {
		panic(err)
	}
	return Budget{values["help.max_bytes"], values["help.max_lines"]}
}

// BudgetFrom ignores an invalid value independently, just as the settings
// catalog would refuse it. Missing/corrupt overrides cannot break offline help.
func BudgetFrom(raw []byte) Budget {
	budget := DefaultBudget()
	var values map[string]json.RawMessage
	if json.Unmarshal(raw, &values) != nil {
		return budget
	}
	for key, dst := range map[string]*int{"help.max_bytes": &budget.Bytes, "help.max_lines": &budget.Lines} {
		var value int64
		err := json.Unmarshal(values[key], &value)
		min, max := int64(256), int64(1048576)
		if key == "help.max_lines" {
			min, max = 4, 10000
		}
		if err == nil && value >= min && value <= max {
			*dst = int(value)
		}
	}
	return budget
}

func LocalBudget() Budget {
	global, err := envhome.GlobalDir()
	if err != nil {
		return DefaultBudget()
	}
	raw, _ := os.ReadFile(filepath.Join(global, "settings.json"))
	return BudgetFrom(raw)
}

func (b Budget) Fits(page string) bool {
	size := Measure(page)
	return size.Bytes <= b.Bytes && size.Lines <= b.Lines
}

// Render preserves a fitting page byte-for-byte. An over-budget page keeps its
// beginning and an explicit notice INSIDE both limits, never an invisible cut.
// The raw measurement is retained by the census, so clipping cannot hide drift.
func (b Budget) Render(page string) string {
	if b.Fits(page) {
		return page
	}
	const notice = "[Help abbreviated; tune help.max_bytes / help.max_lines for the full page.]\n"
	if b.Bytes < len(notice) || b.Lines < 2 {
		return "" // invalid programmatic budget; settings never admit this
	}
	limit := min(len(page), b.Bytes-len(notice)-1)
	for limit > 0 && !utf8.ValidString(page[:limit]) {
		limit--
	}
	prefix := page[:limit]
	lines := strings.SplitAfter(prefix, "\n")
	if len(lines) > b.Lines-1 {
		prefix = strings.Join(lines[:b.Lines-1], "")
	}
	if !strings.HasSuffix(prefix, "\n") {
		prefix += "\n"
	}
	return prefix + notice
}

func Render(page string) string { return LocalBudget().Render(page) }
