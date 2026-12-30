package main


import (
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

const programsUsage = `usage: fleet programs [--json] [--key-file PATH] [--sock PATH] [--timeout MS]
The outside programs Fleet can use on this host, the same programs, jobs and states the Settings
page lists: a heading for each job, one line a program — its name and its version, "found",
"not here", "not known" or "off". --json prints the front op's answer as it is.
fleet programs --json
Help reads nothing.`

// programsOp is the front op the Settings page and this verb both read (fleetd-seats
// optional_programs.rs PROGRAMS_LIST_OP); its only field, `fresh`, is the page's own bypass and
// stays the page's: the verb asks the cached list the page shows.
const programsOp = "optional_programs.list"

// programRow is one entry of the op's {"programs": [...]} answer; the text form reads these fields.
type programRow struct {
	Name    string `json:"name"`
	Job     string `json:"job"`
	Found   *bool  `json:"found"`
	Version string `json:"version"`
	Off     bool   `json:"off"`
}

// programState is the Settings page's own state word for the row (fleetd-console places.rs
// program()): off first, then the version where one was read, then found / not here / not known.
func programState(p programRow) string {
	switch {
	case p.Off:
		return "off"
	case p.Version != "":
		return p.Version
	case p.Found == nil:
		return "not known"
	case *p.Found:
		return "found"
	default:
		return "not here"
	}
}

// programsText renders the op's rows as the page groups them: a heading for each job, then one
// line a program, two spaces in, its name and state.
func programsText(programs []programRow) string {
	var out strings.Builder
	job := ""
	for _, p := range programs {
		if p.Job != job {
			job = p.Job
			if job != "" {
				fmt.Fprintf(&out, "%s\n", job)
			}
		}
		fmt.Fprintf(&out, "  %s: %s\n", p.Name, programState(p))
	}
	return out.String()
}

// servePrograms answers `fleet programs [--json]` on the release's fleet socket. Like every
// authenticated read it needs the caller's own key; with none it says what it needs, as a
// cli.run verb does. No answer from the service is a miss, which serve() reports.
func servePrograms(args []string, call routeCall) routeOutcome {
	keyFile, timeoutMs, socket, forwarded := splitTransport(args)
	if socket != "" {
		call.socket = socket
	}
	if asksHelp(forwarded) {
		fmt.Print(programsUsage)
		return routeOutcome{served: true}
	}
	jsonOut := false
	for _, arg := range forwarded {
		if arg != "--json" {
			fmt.Fprint(os.Stderr, programsUsage)
			return routeOutcome{served: true, exit: 2}
		}
		jsonOut = true
	}
	keyPath := chatKeyPath(keyFile)
	if keyPath == "" {
		fmt.Fprintln(os.Stderr, "fleet programs: no seat key (pass --key-file or set FLEETD_KEY_FILE): this verb is served by fleetd")
		return routeOutcome{served: true, exit: 2}
	}
	timeout := call.timeout
	if timeoutMs > 0 {
		timeout = time.Duration(timeoutMs) * time.Millisecond
	}
	if timeout <= 0 {
		timeout = workListTimeout
	}
	resp, err := callOp(call.socket, keyPath, timeout, proto.Request{Op: programsOp})
	if err != nil {
		return routeOutcome{miss: err}
	}
	if !resp.OK {
		return routeOutcome{miss: frontRefusalErr(resp)}
	}
	if jsonOut {
		fmt.Println(string(resp.Data))
		return routeOutcome{served: true}
	}
	var answer struct {
		Programs []programRow `json:"programs"`
	}
	if err := json.Unmarshal(resp.Data, &answer); err != nil {
		return routeOutcome{miss: fmt.Errorf("%s answer: %w", programsOp, err)}
	}
	fmt.Print(programsText(answer.Programs))
	return routeOutcome{served: true}
}
