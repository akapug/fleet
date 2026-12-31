package workverbs

// This package is the one owner of `fab work`'s verb surface as this client prints it. Two pages show it:
//
//   - BarePage is what bare `fab work` answers (cmd/fleet/workread.go): every verb, one gloss line each.
//   - HelpPage is what `fab work --help` and `fab work VERB --help` answer (cmd/fabc/reads.go readUsage("work")):
//     the verbs fleetd serves, on one usage line, then how the read reaches them.
//
// The surface is one table now, and a verb's flags are one list of it: both pages print every flag the verb takes.
// What still differs between the pages is presentation and is kept as data: each page spells a positional in its own
// case (`<lane>` on the index, LANE on the usage line), carries its own prose, and places a row's flags on its own
// side of the alternate spelling. client/cmd/fabc/workpages_test.go holds the installer's row to the parser that
// accepts its flags and reads the rendered pages, refusing a served verb whose two rows name different flags.

import "strings"

// GlossColumn is the column a row's gloss starts at, and the indent a gloss continues at. It is the width the index
// page has always used, kept so the pages a caller reads every day do not move; it is exported because the guard that
// reads a rendered page has to tell a row from a continuation line.
const GlossColumn = 41

// Verb is one row of the surface.
type Verb struct {
	// Name is the verb as a caller types it.
	Name string
	// Served is whether fleetd's read/lease owner serves the verb, which is what puts it on the usage line.
	Served bool
	// Index and Line are the row's spelling on each page, positionals and all.
	Index, Line string
	// Flags are the flags the verb takes, printed on BOTH pages, bracketed as the verb means them: `[--apply]` is
	// optional, `--lease ID` is required. One list, because a flag one page names and the other does not is a page
	// that tells a caller his flag does not exist.
	Flags []string
	// IndexExtra is a word the index page prints before the flags to name a positional it does not spell out
	// (`list [selectors]`).
	IndexExtra string
	// AlsoIndex and AlsoLine are a second clause on the same row ("release <lane> --stale").
	AlsoIndex, AlsoLine string
	// FlagsLastOnIndex and FlagsLastOnLine print that page's flags after its alternate spelling instead of before
	// it. Stash's row has always done so on both pages.
	FlagsLastOnIndex, FlagsLastOnLine bool
	// Gloss is the index page's summary, one entry per printed line.
	Gloss []string
}

// Rows answers the surface's table. It is exported for the guards that run in client/cmd/fabc's test binary, which is
// the one the gate runs: a comparison nobody runs is not a guard.
func Rows() []Verb { return append([]Verb(nil), verbs...) }

// header and footer are the index page's frame.
const (
	header = "usage: fab work <verb> [--repo PATH]"
	footer = "fleetd serves list, claim, release, stash, gc and repair-remote; peek runs locally."
)

// helpProse is what the usage line is followed by: how each verb's read reaches the resident.
const helpProse = "fleetd serves each: the list reads the lane board of YOUR project (--all walks every registered " +
	"project, past one page, and wants --timeout), and claim, release, stash, gc and repair-remote are one call to the " +
	"resident, which holds the claims lock and the one lease store the list reads; gc moves finished rooms to the trash, " +
	"dry by default; repair-remote puts back a turned remote origin address of a shared checkout, read from the records " +
	"that hold it, never from the caller. Peek runs locally."

var verbs = []Verb{
	{
		Name: "list", Served: true,
		Index: "list", Line: "list",
		IndexExtra: "[selectors]",
		Flags:      []string{"[--json]", "[--all]", "[--repo PATH]"},
		Gloss:      []string{"the lane board: worktree registry x leases, your own lease ids"},
	},
	{
		Name: "claim", Served: true,
		Index: "claim <lane>", Line: "claim LANE",
		Flags: []string{"[--ttl N]", "[--lease ID]", "[--task task/N [--whole|--part]]", "[--at SHA]", "[--repo PATH]"},
		Gloss: []string{"a lease and a private room <repo>-wt/<lane> on lane/<lane>; --at SHA cuts a NEW room on a commit that is not the trunk's tip"},
	},
	{
		Name: "release", Served: true,
		Index: "release [<lane>]", Line: "release [LANE]",
		Flags:     []string{"--lease ID", "[--park]", "[--superseded REASON]", "[--generation N|none]"},
		AlsoIndex: "release <lane> --stale | release <branch> --superseded REASON --tip SHA --by SHA", AlsoLine: "release LANE --stale | release BRANCH --superseded REASON --tip SHA --by SHA",
		Gloss: []string{"give the lease back; a landed room retires, every branch stays"},
	},
	{
		Name: "stash", Served: true,
		Index: "stash push <msg>", Line: "stash push MSG",
		Flags:            []string{"[--lane]", "[--force --reason TEXT]"},
		AlsoIndex:        "stash list|apply|pop|drop|show <msg>",
		AlsoLine:         "stash list|apply|pop|drop|show MSG",
		FlagsLastOnIndex: true,
		FlagsLastOnLine:  true,
		Gloss:            []string{"set a lane's work aside under its own ref"},
	},
	{
		Name:  "peek",
		Index: "peek <committish>", AlsoIndex: "peek --drop <path>",
		Gloss: []string{"a detached read-only room at one commit"},
	},
	{
		Name: "gc", Served: true,
		Index: "gc", Line: "gc",
		Flags: []string{"[--apply]"},
		Gloss: []string{"collect finished rooms (dry by default): never a dirty, unpushed,",
			"occupied, pane-bound or leased room, a seat's home or the shared",
			"checkout; collected rooms move to the trash, branches stay.",
			"`fab work reap` is the same pass"},
	},
	{
		Name: "repair-remote", Served: true,
		Index: "repair-remote", Line: "repair-remote",
		Flags: []string{"[--dry-run]"},
		Gloss: []string{"put back a turned remote origin address of a shared checkout, read from",
			"the records that hold it, never from the caller; --dry-run only says what it would write"},
	},
	{
		Name:  "install-guard",
		Index: "install-guard",
		// The routed installer's own flags (fleetd commit-guard install, which the kept client's installGuard passes
		// through), which the page guards hold this row to; --repo is the page header's.
		Flags: []string{"[--apply]", "[--profile leak|rail]", "[--registered]", "[--restore]", "[--downgrade-push-tests]"},
		Gloss: []string{"the repository's commit and push guards"},
	},
	{
		Name:  "clone",
		Index: "clone SRC [DST]", AlsoIndex: "clone --view REV SRC [DST]",
		Flags: []string{"[-- CLONE-ARGS]"},
		Gloss: []string{"a git clone born under the leak guard when its source is guarded"},
	},
}

// indexRow is one verb's index-page row: the grammar a caller reads, then its gloss lines.
func indexRow(v Verb) (grammar string, gloss []string) {
	grammar = "  " + v.Index + clause(one(v.IndexExtra))
	if !v.FlagsLastOnIndex {
		grammar += clause(v.Flags)
	}
	if v.AlsoIndex != "" {
		grammar += " | " + v.AlsoIndex
	}
	if v.FlagsLastOnIndex {
		grammar += clause(v.Flags)
	}
	return grammar, v.Gloss
}

// lineClause is one verb's clause on the usage line.
func lineClause(v Verb) string {
	out := v.Line
	if !v.FlagsLastOnLine {
		out += clause(v.Flags)
	}
	if v.AlsoLine != "" {
		out += " | " + v.AlsoLine
	}
	if v.FlagsLastOnLine {
		out += clause(v.Flags)
	}
	return out
}

// one is a single optional word as a clause list, or nothing.
func one(word string) []string {
	if word == "" {
		return nil
	}
	return []string{word}
}

func clause(flags []string) string {
	if len(flags) == 0 {
		return ""
	}
	return " " + strings.Join(flags, " ")
}

// BarePage is the index page bare `fab work` answers. It has no trailing newline: its printer adds one.
func BarePage() string {
	var b strings.Builder
	b.WriteString(header)
	for _, v := range verbs {
		grammar, gloss := indexRow(v)
		b.WriteString("\n")
		switch {
		case len(gloss) == 0:
			b.WriteString(grammar)
		case len(grammar) <= GlossColumn:
			b.WriteString(grammar + strings.Repeat(" ", GlossColumn-len(grammar)) + gloss[0])
			gloss = gloss[1:]
		default:
			b.WriteString(grammar + "\n" + strings.Repeat(" ", GlossColumn) + gloss[0])
			gloss = gloss[1:]
		}
		for _, line := range gloss {
			b.WriteString("\n" + strings.Repeat(" ", GlossColumn) + line)
		}
	}
	return b.String() + "\n" + footer
}

// HelpPage is the usage page `fab work --help` and `fab work VERB --help` answer, without the newline its printer
// adds. The verbs fleetd serves are on the line; clone is the kept client's own verb and its two words close the
// line, because the index row of the same table already lists it; peek is local and the prose says so.
func HelpPage() string {
	var clauses []string
	for _, v := range verbs {
		if v.Served {
			clauses = append(clauses, lineClause(v))
		}
	}
	return "usage: fab work " + strings.Join(append(clauses, "clone SRC [DST]"), " | ") + "\n" + helpProse
}
