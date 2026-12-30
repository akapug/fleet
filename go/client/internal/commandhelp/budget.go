package commandhelp

// Help is a local read with fixed page size bounds.
import (
	"strings"
	"unicode/utf8"
)

const (
	DefaultMaxBytes = 8192
	DefaultMaxLines = 80
)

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
	return Budget{Bytes: DefaultMaxBytes, Lines: DefaultMaxLines}
}

func LocalBudget() Budget {
	return DefaultBudget()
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
	const notice = "[Help abbreviated to fit the help page limit.]\n"
	if b.Bytes < len(notice) || b.Lines < 2 {
		return "" // invalid programmatic budget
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
