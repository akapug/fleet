package commandhelp

import (
	_ "embed"
	"strings"
)

//go:embed task_usage.txt
var taskUsageFile string

// section is the text between `## <name>` and the next marker, with no trailing newline.
func section(name string) string {
	marker := "\n## " + name + "\n"
	at := strings.Index(taskUsageFile, marker)
	if at < 0 {
		panic("task_usage.txt holds no " + name + " section")
	}
	rest := taskUsageFile[at+len(marker):]
	if end := strings.Index(rest, "\n## "); end >= 0 {
		rest = rest[:end]
	}
	return strings.TrimRight(rest, "\n")
}

// TaskPage is the `fab task` page readUsage("task") prints after its "Create a task: ..." lead
// (cmd/fabc/reads.go): the grammar and its prose, `usage: fab task show ID ...` through the last clock line.
var TaskPage = section("task") + "\n"

// StanddownUsage is what `fab task standdown --help` prints (cmd/fleet/commandusage.go).
var StanddownUsage = section("standdown")

// PlacePage is what `fab task place --help` prints (cmd/fleet/commandusage.go): the placement door's
// usage line, then its prose. fleetd-tasks places.rs usage is this page's first line.
var PlacePage = section("place")
