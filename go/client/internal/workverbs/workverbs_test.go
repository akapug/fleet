package workverbs

// These two pages were lifted byte for byte from the two literals that printed them before this package owned
// them: cmd/fleet/workread.go's workUsage (the index) and cmd/fabc/reads.go's readUsage("work") (the usage
// line). They are the proof the move changed nothing a caller reads, so they are written as the pre-move tree
// printed them and are not to be edited to fit a renderer.

import (
	"strings"
	"testing"
)

const preMoveBarePage = `usage: fab work <verb> [--repo PATH]
  list [selectors]                       the lane board: worktree registry x leases, your own lease ids
  claim <lane> [--ttl N] [--lease ID] [--task task/N --whole|--part]
                                         a lease and a private room <repo>-wt/<lane> on lane/<lane>
  release [<lane>] --lease ID [--park] [--superseded REASON] | release <lane> --stale
                                         give the lease back; a landed room retires, every branch stays
  stash push <msg> | stash list|apply|pop|drop|show <msg> [--lane]
                                         set a lane's work aside under its own ref
  peek <committish> | peek --drop <path> a detached read-only room at one commit
  gc [--apply]                           collect finished rooms (dry by default): never a dirty, unpushed,
                                         occupied, pane-bound or leased room, a seat's home or the shared
                                         checkout; collected rooms move to the trash, branches stay.
                                         ` + "`" + `fab work reap` + "`" + ` is the same pass
  install-guard [--apply]                the repository's commit and push guards
  clone SRC [DST] [-- CLONE-ARGS] | clone --view REV SRC [DST]
                                         a git clone born under the leak guard when its source is guarded
fleetd serves list, claim, release, stash and gc; peek runs locally.`

const preMoveHelpPage = `usage: fab work list [--json] [--all] [--repo PATH] | claim LANE [--ttl N] [--lease ID] [--task task/N --whole|--part] | release [LANE] --lease ID [--park] [--superseded REASON] [--generation N|none] | release LANE --stale | stash push MSG | stash list|apply|pop|drop|show MSG [--lane] [--force --reason TEXT] | gc [--apply]
fleetd serves each: the list reads the lane board of YOUR project (--all walks every registered project, past one page, and wants --timeout), and claim, release, stash and gc are one call to the resident, which holds the claims lock and the one lease store the list reads; gc moves finished rooms to the trash, dry by default. Peek runs locally.`

// The index page's cures, row by row: the pre-move tree printed these rows and the tree now prints the corrected one.
// Each correction names a flag the verb already took and one page already printed, so no caller follows a new
// behaviour - he is told about one he was told did not exist.
//
// The fifth row is not a move cure: it is a flag the installer GAINED. `install-guard --restore` removes the hooks the
// native installer wrote and puts back what it replaced, and the page row that already lists that verb's other flags
// has to list it, or the page teaches a refusal of the verb's own undo.
//
// The claim row's cure is the argv trap: `--task task/N --whole|--part` read as if --part took a value, so a
// caller who copied the page ran `--part 1` and the parser read `1` as the LANE - a silent claim of a lane named
// 1, or a usage refusal when the value was not a lane. The parser is right (both are booleans); the page was
// wrong. The alternation is bracketed now, and the usage line takes the same cure (helpCures below).
var indexCures = [][2]string{
	{
		"\n  list [selectors]                       the lane board:",
		"\n  list [selectors] [--json] [--all] [--repo PATH]\n" + indent + "the lane board:",
	},
	{
		"\n  release [<lane>] --lease ID [--park] [--superseded REASON] | release <lane> --stale",
		"\n  release [<lane>] --lease ID [--park] [--superseded REASON] [--generation N|none] | release <lane> --stale",
	},
	{
		"\n  stash push <msg> | stash list|apply|pop|drop|show <msg> [--lane]",
		"\n  stash push <msg> | stash list|apply|pop|drop|show <msg> [--lane] [--force --reason TEXT]",
	},
	{
		"\n  install-guard [--apply]                the repository's commit and push guards",
		"\n  install-guard [--apply] [--profile leak|rail] [--registered]\n" + indent +
			"the repository's commit and push guards",
	},
	{
		"\n  install-guard [--apply] [--profile leak|rail] [--registered]\n" + indent +
			"the repository's commit and push guards",
		"\n  install-guard [--apply] [--profile leak|rail] [--registered] [--restore]\n" + indent +
			"the repository's commit and push guards",
	},
	{
		"\n  claim <lane> [--ttl N] [--lease ID] [--task task/N --whole|--part]",
		"\n  claim <lane> [--ttl N] [--lease ID] [--task task/N [--whole|--part]]",
	},
	{
		"\n  claim <lane> [--ttl N] [--lease ID] [--task task/N [--whole|--part]]",
		"\n  claim <lane> [--ttl N] [--lease ID] [--task task/N [--whole|--part]] [--at SHA]",
	},
	{
		"\n  claim <lane> [--ttl N] [--lease ID] [--task task/N [--whole|--part]] [--at SHA]",
		"\n  claim <lane> [--ttl N] [--lease ID] [--task task/N [--whole|--part]] [--at SHA] [--repo PATH]",
	},
	// And the gloss that goes with it: --at is not a flag a reader of the index can infer, so the row says what it
	// cuts and where.
	{
		"\n" + indent + "a lease and a private room <repo>-wt/<lane> on lane/<lane>",
		"\n" + indent + "a lease and a private room <repo>-wt/<lane> on lane/<lane>; --at SHA cuts a NEW room on a commit that is not the trunk's tip",
	},
	{
		"\n  install-guard [--apply] [--profile leak|rail] [--registered] [--restore]\n" + indent +
			"the repository's commit and push guards",
		"\n  install-guard [--apply] [--profile leak|rail] [--registered] [--restore] [--downgrade-push-tests]\n" + indent +
			"the repository's commit and push guards",
	},
	{
		"release <lane> --stale",
		"release <lane> --stale | release <branch> --superseded REASON --tip SHA --by SHA",
	},
	{
		"`fab work reap` is the same pass\n  install-guard",
		"`fab work reap` is the same pass\n" +
			"  repair-remote [--dry-run]              put back a turned remote origin address of a shared checkout, read from\n" +
			indent + "the records that hold it, never from the caller; --dry-run only says what it would write\n" +
			"  install-guard",
	},
	{
		"fleetd serves list, claim, release, stash and gc; peek runs locally.",
		"fleetd serves list, claim, release, stash, gc and repair-remote; peek runs locally.",
	},
}

// indent is where a row's gloss starts, on the row or on the continuation line beneath a row too long for the column.
var indent = strings.Repeat(" ", GlossColumn)

// correctedIndexPage is the index page as this tree prints it: the pre-move page with each named cure applied.
func correctedIndexPage(t *testing.T) string {
	t.Helper()
	page := preMoveBarePage
	for _, cure := range indexCures {
		if strings.Count(page, cure[0]) != 1 {
			t.Fatalf("the pre-move page does not carry the row this cure names: %q", cure[0])
		}
		page = strings.Replace(page, cure[0], cure[1], 1)
	}
	return page
}

// TestTheIndexPageIsThePreMovePagePlusItsNamedCures is the fold's receipt. The move alone changed no byte (the fold
// commit's own golden held the page exactly as the literal rendered it); the cures are the five rows above and
// nothing else, so a sixth row drifting makes this red rather than passing as "close enough".
func TestTheIndexPageIsThePreMovePagePlusItsNamedCures(t *testing.T) {
	want := correctedIndexPage(t)
	if got := BarePage(); got != want {
		t.Errorf("the index page moved past its named cures:\n--- want\n%s\n--- got\n%s", want, got)
	}
}

// helpCures are the usage line's cures, the same shape as indexCures. The usage page took none at the move (it
// already named every flag, which is what made the index the stale copy); the claim row's argv trap is the first,
// and it is the same cure as the index's: the alternation is bracketed so a caller reads --part as the boolean it is.
var helpCures = [][2]string{
	{
		"claim LANE [--ttl N] [--lease ID] [--task task/N --whole|--part]",
		"claim LANE [--ttl N] [--lease ID] [--task task/N [--whole|--part]]",
	},
	// A room that must stand on a commit that is not the trunk's tip was one `git reset --hard` away, which the guard
	// refuses; the claim now takes the commit itself, so the usage page names it or teaches the refusal's cure as a
	// flag that does not exist.
	{
		"claim LANE [--ttl N] [--lease ID] [--task task/N [--whole|--part]]",
		"claim LANE [--ttl N] [--lease ID] [--task task/N [--whole|--part]] [--at SHA]",
	},
	{
		"claim LANE [--ttl N] [--lease ID] [--task task/N [--whole|--part]] [--at SHA]",
		"claim LANE [--ttl N] [--lease ID] [--task task/N [--whole|--part]] [--at SHA] [--repo PATH]",
	},
	{
		"release LANE --stale",
		"release LANE --stale | release BRANCH --superseded REASON --tip SHA --by SHA",
	},
	{
		"gc [--apply]\n",
		"gc [--apply] | clone SRC [DST]\n",
	},
	{
		"gc [--apply] | clone SRC [DST]\n",
		"gc [--apply] | repair-remote [--dry-run] | clone SRC [DST]\n",
	},
	{
		"and claim, release, stash and gc are one call to the resident, which holds the claims lock and the one lease store the list reads; gc moves finished rooms to the trash, dry by default. Peek runs locally.",
		"and claim, release, stash, gc and repair-remote are one call to the " +
			"resident, which holds the claims lock and the one lease store the list reads; gc moves finished rooms to the trash, " +
			"dry by default; repair-remote puts back a turned remote origin address of a shared checkout, read from the records " +
			"that hold it, never from the caller. Peek runs locally.",
	},
}

// correctedHelpPage is the usage page as this tree prints it: the pre-move page with each named cure applied.
func correctedHelpPage(t *testing.T) string {
	t.Helper()
	page := preMoveHelpPage
	for _, cure := range helpCures {
		if strings.Count(page, cure[0]) != 1 {
			t.Fatalf("the pre-move usage page does not carry the clause this cure names: %q", cure[0])
		}
		page = strings.Replace(page, cure[0], cure[1], 1)
	}
	return page
}

// TestTheUsagePageIsThePreMovePagePlusItsNamedCures: the usage page is the pre-move page plus the cures above and
// nothing else, so a clause drifting makes this red rather than passing as "close enough".
func TestTheUsagePageIsThePreMovePagePlusItsNamedCures(t *testing.T) {
	want := correctedHelpPage(t)
	if got := HelpPage(); got != want {
		t.Errorf("the usage page moved past its named cures:\n--- want\n%s\n--- got\n%s", want, got)
	}
}

func TestEveryRowIsARenderedVerb(t *testing.T) {
	indexRows, lineClauses := 0, 0
	for _, v := range verbs {
		grammar, _ := indexRow(v)
		if !strings.Contains(BarePage(), "\n"+grammar) {
			t.Errorf("the index page carries no row for %s (%q)", v.Name, grammar)
		}
		indexRows++
		if v.Served {
			if !strings.Contains(HelpPage(), lineClause(v)) {
				t.Errorf("the usage page carries no clause for %s (%q)", v.Name, lineClause(v))
			}
			lineClauses++
		}
	}
	if indexRows < 8 || lineClauses < 5 {
		t.Fatalf("rendered %d index rows and %d usage clauses: the reader saw almost nothing", indexRows, lineClauses)
	}
}
