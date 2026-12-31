package main

// checks --pushed is the push hook's form (fleetd-gates commitguard hooks.rs PUSH): leak and export-private-names over
// what the outgoing commits ADD, read with one git process for the whole range. The final tree is not enough: a key one
// commit adds and a later one removes still leaves with the push. What a commit or an annotated tag says of itself leaves
// too (pushed_words.go): its message, and who made it.

import (
	"cmp"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"
)

// addedFile is what one commit adds to one file: each added line at its line number, and the lines it takes away.
type addedFile struct {
	commit, path   string
	created        bool
	renamed        bool
	added, removed []string
}

func (f addedFile) newName() bool { return f.created || f.renamed }

// pushedChecks exits exitPass, exitFound, exitFoundNoted (nothing found but names in what commits and tags say of themselves,
// or, in a project without settings of its own, what notedKinds holds), or exitError when leak could not judge. The hook
// refuses all but the first, and the third unless the remote is proven private.
// Names that cannot be read say UNKNOWN and change nothing, since a box may have no list; on the way to a repository that
// judge.public_repos names they stop the push: what the world reads there is not taken back.
func pushedChecks(args []string, w io.Writer) int {
	flags := flag.NewFlagSet("--pushed", flag.ContinueOnError)
	flags.SetOutput(io.Discard)
	root := flags.String("root", "", "checkout that pushes")
	remote := flags.String("remote", "", "the remote pushed to, as git names it to pre-push")
	url := flags.String("url", "", "the address pushed to, as git gives it to pre-push")
	tip := flags.String("tip", "", "the pushed object")
	old := flags.String("old", "", "the remote's object for the ref, all zeros for a new one")
	settings := flags.String("settings", "", "absolute path to trusted checker settings")
	remoteRefs := flags.String("remote-refs", "", "optional live ls-remote snapshot written by shared-history in the same push")
	guard := flags.String("guard", "", "the guard program, which says the live tips of an approved upstream")
	// commit-guard private-name --change: a staged tree is judged as a commit, which nobody keeps and nobody is sent.
	commit := flags.String("commit", "", "the tip is a commit made of what is staged: judge the names and needles in its files alone, by line; the value is what the first names of the list are, by comma")
	var hide masker
	unjudged := func(why any) int {
		text := fmt.Sprint(why)
		// A push by address has the address for the remote's name, and a git error quotes it: a login can stand in it.
		for _, said := range []string{*url, *remote} {
			if said != "" {
				text = strings.ReplaceAll(text, said, "<remote>")
			}
		}
		fmt.Fprintf(w, "not checked: %s\n", hide.shown(text))
		return exitError
	}
	if err := flags.Parse(args); err != nil || *root == "" || *tip == "" || flags.NArg() != 0 {
		return unjudged("--pushed needs --root, --remote, --tip and --old")
	}
	if *settings == "" {
		exe, err := os.Executable()
		if err != nil {
			return unjudged(err)
		}
		*settings = filepath.Join(filepath.Dir(exe), "..", defaultSettings)
	}
	needles, why := pushNeedles(*root)
	hide.needles = needles
	s, err := loadScanSettings(*settings)
	if err != nil {
		// The lists that mask are named in it, so its own path is not shown.
		return unjudged(strings.ReplaceAll(err.Error(), *settings, defaultSettings))
	}
	hide.leak = s.Leak
	hide.names, _ = readPrivateNames(s.Leak, editNamesPath(s.Leak))
	hide.parts = splitNameParts(hide.names)
	// Outgoing: reachable from the tip, and neither from what the remote says it holds nor from the ref's old object. With
	// neither, every commit under the tip is outgoing. This clone's own refs/remotes are not asked: they stand as of the last
	// fetch, and name what the remote has dropped since.
	// No remote at all is the question a repository is asked before it is made public: the whole history, held to what the world
	// may read, whatever its remotes hold and its audience says.
	revs := []string{*tip}
	var remotes [][2]string
	if *commit != "" {
		revs = []string{*tip + "^!"} // What no parent holds.
		if remotes, err = localRemoteConfig(*root); err != nil {
			return unjudged("the repository's own remotes cannot be read")
		}
	}
	held := ""
	if strings.Trim(*old, "0") != "" {
		if _, err := git(*root, "cat-file", "-e", *old+"^{commit}"); err == nil {
			held = *old
			revs = append(revs, "^"+held)
		}
	}
	var extraNotes []string
	if *remote != "" {
		addr := cmp.Or(*url, *remote)
		has, answered := readRemoteRefs(*remoteRefs, addr)
		if !answered {
			has, answered = askRemote(*root, addr)
		}
		seen := make(map[string]struct{}, len(has)+1)
		if held != "" {
			seen[held] = struct{}{}
		}
		for _, id := range has {
			if _, dup := seen[id]; dup {
				continue
			}
			seen[id] = struct{}{}
			revs = append(revs, "^"+id)
		}
		if !answered {
			extraNotes = append(extraNotes, "the remote did not say what it holds, so every commit not under the ref's old one is read as if it leaves now")
		}
	}
	// --ignore-missing: what the remote holds and this clone does not have cannot be under the tip.
	if _, err := git(*root, "cat-file", "-e", *tip); err != nil {
		return unjudged(err)
	}
	log := newGitCmd(*root, "-c", "core.quotepath=off", "log", "--root", "--cc", "--raw", "-p", "-U0", "--text", "--find-renames", "--irreversible-delete", "--no-textconv",
		"--no-ext-diff", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "--format=%x01%H", "--ignore-missing", "--stdin", "--")
	log.Stdin = strings.NewReader(strings.Join(revs, "\n") + "\n")
	var logSaid strings.Builder
	log.Stderr = &logSaid
	read, err := log.Output()
	if err != nil {
		return unjudged(fmt.Sprintf("git log: %v: %s", err, strings.TrimSpace(logSaid.String())))
	}
	out := string(read)
	outgoing := strings.Count(out, "\n\x01")
	if strings.HasPrefix(out, "\x01") {
		outgoing++
	}
	words, err := pushedWords(*root, out, *tip)
	if err != nil {
		return unjudged(err)
	}
	if len(words) == 0 {
		fmt.Fprintf(w, "nothing new to scan: every commit under %.12s is already on the remote you named\n", *tip)
		return exitPass
	}
	at := GitTree{Root: *root, Rev: *tip + "^{tree}"} // Not a bare id: two files are read of it, so the whole tree is not listed.
	allow, err := readLeakAllow(at, s.Leak)
	if err != nil {
		return unjudged(err)
	}
	base := pushBase(*root, s, *tip, held)
	if base == nil && *commit != "" { // A repository's first commit: nothing stood before it, so no row admits a name.
		empty, err := git(*root, "hash-object", "-t", "tree", os.DevNull)
		if err != nil {
			return unjudged(err)
		}
		base = GitTree{Root: *root, Rev: strings.TrimSpace(empty)}
	}
	if base == nil {
		return unjudged("no base: this store has no main ref, no old commit of the pushed ref and no HEAD, so fetch main into it and push again")
	}
	namesFilePath := editNamesPath(s.Leak)
	if file, two := namedNamesFile(s.Leak); file != "" {
		if _, err := os.Stat(file); err != nil || !filepath.IsAbs(file) {
			return unjudged("the private names file the environment names is not there, or not named by its whole path, so no name could be looked for")
		}
		namesFilePath = file
		if two != "" {
			extraNotes = append(extraNotes, two)
		}
	}
	listed, namesWhy, broken := namesFile(s.Leak, namesFilePath)
	if broken {
		return unjudged("this host's private names file " + namesWhy + ", so no name could be looked for; mend that file")
	}
	from := GitTree{Root: *root, Rev: base.(GitTree).Rev + "^{tree}"} // As at.
	policy, named := privateDeltaPolicy(from, s.Leak, namesFilePath)
	// The host may have replaced the list while the remote answered. Mask both snapshots,
	// with the judging list first so its entry numbers still match the refusal.
	if named && !slices.Equal(policy.names, hide.names) {
		hide.names = slices.Concat(policy.names, hide.names)
		hide.parts = slices.Concat(policy.parts, hide.parts)
	}
	empty := listed && len(hide.names) == 0
	if *remote == "" { // Before a repository is made public, and at a commit, what nobody looked for is not clean.
		asked := "no remote is named, and "
		if *commit != "" {
			asked = ""
		}
		if !named && !empty {
			return unjudged(asked + "this host's private names were not read: " + cmp.Or(namesWhy, "unavailable"))
		}
		if why != "" {
			return unjudged(asked + "this host's private needles were not read: " + why)
		}
	}
	if !named && !empty {
		if slug := listedPublic(*url); slug != "" {
			return unjudged(fmt.Sprintf("the world reads %s (%s), and this host's private names were not read: %s. Put the list into "+
				"local-names.json in the fleet home's _global folder ({\"%s\":[]} if this host has none to keep)",
				slug, publicReposKey, cmp.Or(namesWhy, "unavailable"), s.Leak.NamesKeys[0]))
		}
		extraNotes = append(extraNotes, "UNKNOWN: private names unavailable, so no name was looked for; not a pass")
	}
	l := s.Leak
	if *commit != "" {
		l.Patterns = nil // The push looks for these; a commit is asked for the host's own lists.
	}
	var host []LeakAllow
	by := ""
	if named {
		file, rows, said := hostAllowRows(*root, l.IDLen)
		by = hide.shown(file)
		if said != "" {
			extraNotes = append(extraNotes, fmt.Sprintf("the allow file %s (%s) %s", by, hostAllowKey, said))
		}
		host = append(slices.Clone(policy.allow), rows...)
	}
	if why != "" {
		extraNotes = append(extraNotes, fmt.Sprintf("UNKNOWN: the private needles %s, so none was looked for; not a pass", why))
	}
	l.Patterns = slices.DeleteFunc(slices.Clone(l.Patterns), func(p Pattern) bool { return slices.Contains(l.PushPasses, p.Class) })
	prefilters := leakPrefilters(l.Patterns)
	secrets := l // For words: a home folder or an address in a message is often another's own, a credential never is.
	secrets.Patterns = slices.DeleteFunc(slices.Clone(l.Patterns), func(p Pattern) bool { return p.Class != "SECRET" })
	secretPrefilters := leakPrefilters(secrets.Patterns)
	hasOwn := ownSettings(*root, at, from)
	var audience string
	var audienceErr error
	world := true // Held to what the world may read, on a private remote too, unless its own word is a lesser one or none.
	localAllowed := false
	if !hasOwn {
		audience, _, audienceErr = ownConfig(*root, audienceKey)
		audience = strings.ToUpper(strings.TrimSpace(audience))
		switch {
		case audienceErr != nil:
		case *commit != "": // Nobody else reads it: its own word is LOCAL, or it has none and no remote.
			localAllowed = audience == "LOCAL" || audience == "" && len(remotes) == 0
		case audience == "LOCAL" && localFolder(*url):
			localAllowed = true
			world = false
		case audience == "LOCAL", audience == "TEAM", audience == "":
			world = false
		}
		world = world || *remote == ""
	}
	unprovenRemote := *remote == "" || listedPublic(*url) != ""
	mayNoteFiles := !hasOwn && !world
	mayNoteWords := *remote != "" && (hasOwn || !world)
	privateCommit := *commit != "" && !hasOwn && audienceErr == nil && audience != "WORLD" && len(remotes) > 0 &&
		!slices.ContainsFunc(remotes, func(r [2]string) bool { return listedPublic(r[1]) != "" })
	var ownMap map[string]string
	var ownDisabledWhy string
	var ownWhys []string
	ownRead, ownLines, ownExtraLines := false, 0, 0
	notedHostPaths, notedProjectNames, notedWords, notedLocal := 0, 0, 0, 0
	var refusedLines, refusedChecks, notedChecks, notedDetails []string
	nameHolders := map[string]bool{}
	addCheck := func(list *[]string, check string) {
		if !slices.Contains(*list, check) {
			*list = append(*list, check)
		}
	}
	ours := ownAccount()
	marks, marksSaid := nameMarks(editNamesPath(l), policy.names)
	ours.marks = marks
	barred := map[string]bool{} // The names found that are marked as no project.
	behind := ""
	theirs := sync.OnceValue(func() upstreamSaid { return upstreamHeld(*root, *guard, *remote, *url, revs) })
	note := func() upstreamSaid { said := theirs(); behind = said.behind; return said }
	published := map[string]bool{} // Those of them with a finding.
	undone := takeOuts(*root, words)
	unquote(*root, words, undone)
	files, large := withoutLargeTakeOuts(parseAdded(out), undone)
	extraNotes = append(extraNotes, large...)
	readPictures(*root, files)
	fullBlobs := readBlockStateBlobs(*root, files, s.UnscannedDirs, l, prefilters)
	for i, f := range files {
		if inAny(f.path, s.UnscannedDirs) {
			continue
		}
		if *commit != "" {
			f.commit = "this commit" // Its id names nothing that stays.
		}
		if f.path == l.AllowFile {
			f.added, f.removed = withoutHeldPaths(at, f.added), withoutHeldPaths(at, f.removed)
		}
		body, shown := strings.Join(f.added, "\n"), hide.shown(f.path)
		var full []byte
		if fullBlobs != nil {
			full = fullBlobs[i]
		}
		if gone := undone[f.commit]; gone != "" {
			// What it gets back stood on main before: said, by count and file, and not refused. The landing may have been
			// the one that took a leaked thing away.
			leakLines := map[int]bool{}
			pathHit := false
			for _, h := range scanLeakContentWithState(f.path, "", "", []byte(body), full, l, prefilters, nil, nil) {
				if admitted(allow, h) < 0 {
					if h.line == 0 {
						pathHit = true
					} else {
						leakLines[h.line] = true
					}
				}
			}
			n := 0
			for idx, line := range f.added {
				hit := pathHit || leakLines[idx+1] ||
					needleLines(addedFile{added: []string{line}}, needles) > 0 ||
					named && len(privateAdded(f.path, "", line, policy.names, policy.parts, host)) > 0
				if hit {
					n++
				}
			}
			if n > 0 {
				extraNotes = append(extraNotes, fmt.Sprintf("%.12s: %s: brings back %d line(s) a check names, they were on main before %.12s", f.commit, shown, n, gone))
			}
			continue
		}
		// The allow file holds the tokens its rows admit, so only the names and needles are looked for in it.
		if f.path != l.AllowFile {
			for _, h := range scanLeakContentWithState(f.path, shown, shown, []byte(body), full, l, prefilters, nil, nil) {
				if admitted(allow, h) >= 0 {
					continue
				}
				if note().held[f.commit] {
					published[f.commit] = true
					break
				}
				advice := leakAdvice(h.Code, l.AllowFile)
				what, cure, hasCure := strings.Cut(advice, "; ")
				if !hasCure {
					cure = what
				}
				switch {
				case mayNoteFiles && isNoted(h.Code, h.token, ours):
					notedHostPaths++
					notedDetails = append(notedDetails, fmt.Sprintf("%.12s %s: %s: this host's own path", f.commit, h.Where, h.Code))
					addCheck(&notedChecks, "leak")
				case localAllowed:
					notedLocal++
					notedDetails = append(notedDetails, fmt.Sprintf("%.12s %s: %s: %s", f.commit, h.Where, h.Code, advice))
					addCheck(&notedChecks, "leak")
				default:
					refusedLines = append(refusedLines, fmt.Sprintf("REFUSED by: leak, %.12s %s: %s: %s, %s", f.commit, h.Where, h.Code, what, cure))
					addCheck(&refusedChecks, "leak")
				}
			}
		}
		n := needleLines(f, needles)
		if n > 0 {
			if !ownRead {
				ownRead = true
				switch {
				case slices.ContainsFunc(remotes, func(r [2]string) bool { return listedPublic(r[1]) != "" }):
					ownDisabledWhy = "repository has a public remote"
				case *remote == "" && *commit == "":
					ownDisabledWhy = "no remote given"
				case listedPublic(*url) != "":
					ownDisabledWhy = "repository has a public remote"
				case hasOwn:
					ownDisabledWhy = "repository has its own checks/settings.json"
				default:
					ownMap, ownDisabledWhy = ownNames(*root, base)
				}
			}
			fileOwn, fileOwnWhys, other := classifyNeedleLines(f, needles, ownMap)
			if other == 0 {
				if *commit != "" {
					extraNotes = append(extraNotes, fmt.Sprintf("%.12s: %s: own name (%s), allowed in this private repository", f.commit, shown, strings.Join(fileOwnWhys, ", ")))
				} else if !localFolder(*url) { // Nobody else reads that one.
					ownLines += fileOwn
					for _, why := range fileOwnWhys {
						if !slices.Contains(ownWhys, why) {
							ownWhys = append(ownWhys, why)
						}
					}
					if mayNoteFiles || localAllowed {
						addCheck(&notedChecks, "export-private-names")
					} else {
						refusedLines = append(refusedLines, fmt.Sprintf("REFUSED by: export-private-names, %.12s: OWN_NAME: %d added line(s) of %s hold this repository's own name (%s), replace it with a generic word", f.commit, fileOwn, shown, strings.Join(fileOwnWhys, ", ")))
						addCheck(&refusedChecks, "export-private-names")
					}
				} else {
					extraNotes = append(extraNotes, fmt.Sprintf("%.12s: %s: own name (%s), allowed to local folder", f.commit, shown, strings.Join(fileOwnWhys, ", ")))
				}
			} else {
				notOwnWhy := ownDisabledWhy
				if notOwnWhy == "" {
					notOwnWhy = "not among this repository's own names"
				}
				// Never the needle, in the path neither. No allow row admits one, as at the commit.
				if localAllowed {
					notedLocal++
					notedDetails = append(notedDetails, fmt.Sprintf("%.12s: PRIVATE_NEEDLE: %d added line(s) of %s hold a private needle — not own name (%s)", f.commit, other, shown, notOwnWhy))
					addCheck(&notedChecks, "export-private-names")
				} else {
					refusedLines = append(refusedLines, fmt.Sprintf("REFUSED by: export-private-names, %.12s: PRIVATE_NEEDLE: %d added line(s) of %s hold a private needle — not own name (%s), replace it with a generic word", f.commit, other, shown, notOwnWhy))
					addCheck(&refusedChecks, "export-private-names")
					refusedLines = append(refusedLines, whereHeld(f, shown, func(line string) []string { return needleKinds(line, needles, ownMap) })...)
				}
				if fileOwn > 0 {
					ownExtraLines += fileOwn
					for _, why := range fileOwnWhys {
						if !slices.Contains(ownWhys, why) {
							ownWhys = append(ownWhys, why)
						}
					}
				}
			}
		}
		if !named {
			continue
		}
		count := func(allow []LeakAllow) (n int, byName map[string]int) {
			byName = map[string]int{}
			added := []map[string]int{privateAdded(f.path, strings.Join(f.removed, "\n"), body, policy.names, policy.parts, allow)}
			if f.newName() {
				added = append(added, privateAdded(f.path, "", f.path, policy.names, policy.parts, allow))
			}
			for _, words := range added {
				for name, times := range words {
					n += times
					byName[name] += times
				}
			}
			return n, byName
		}
		n, byName := count(host)
		if by != "" {
			if all, _ := count(policy.allow); all > n {
				extraNotes = append(extraNotes, fmt.Sprintf("%.12s: admitted, not refused: %d private name(s) (by %s) in %s", f.commit, all-n, by, shown))
			}
		}
		if n > 0 {
			refusedN, notedProjN, localN := 0, 0, 0
			for name, times := range byName {
				switch {
				case (mayNoteFiles || privateCommit) && isNoted("EXPORT_PRIVATE_NAMES", name, ours):
					notedProjN += times
				case localAllowed:
					localN += times
				default:
					refusedN += times
					if ours.marks[name] != markProject {
						barred[name] = true
					}
				}
			}
			// Never the name, and the path as it may be shown.
			if refusedN > 0 {
				refusedLines = append(refusedLines, fmt.Sprintf("REFUSED by: export-private-names, %.12s: EXPORT_PRIVATE_NAMES: %d private name(s) added in %s, replace with a generic word", f.commit, refusedN, shown))
				addCheck(&refusedChecks, "export-private-names")
				nameHolders[f.commit] = true
				first := strings.FieldsFunc(*commit, func(r rune) bool { return r == ',' }) // None at a push.
				refusedLines = append(refusedLines, whereHeld(f, shown, func(line string) []string {
					return nameKinds(line, policy, byName, first)
				})...)
				if tracked := nameInTrackedPath(at, byName); len(tracked) > 0 {
					low := strings.ToLower(f.path)
					own := false
					for name := range byName {
						if strings.Contains(low, strings.ToLower(name)) {
							own = true
							break
						}
					}
					if own {
						refusedLines = append(refusedLines, "it is in the name of a tracked file: git mv it to a generic name and change its mentions in the same commit")
					} else {
						kind := "file "
						if len(tracked) > 1 {
							kind = "files "
						}
						named := make([]string, len(tracked))
						for i, path := range tracked {
							named[i] = hide.shown(path)
						}
						refusedLines = append(refusedLines, "a refused name is in the name of tracked "+kind+strings.Join(named, ", "))
					}
				}
			}
			if notedProjN > 0 {
				notedProjectNames += notedProjN
				notedDetails = append(notedDetails, fmt.Sprintf("%.12s: EXPORT_PRIVATE_NAMES: %d private name(s) added in %s (marked as project)", f.commit, notedProjN, shown))
				addCheck(&notedChecks, "export-private-names")
			}
			if localN > 0 {
				notedLocal += localN
				notedDetails = append(notedDetails, fmt.Sprintf("%.12s: EXPORT_PRIVATE_NAMES: %d private name(s) added in %s", f.commit, localN, shown))
				addCheck(&notedChecks, "export-private-names")
			}
		}
	}
	// What a commit or tag says of itself is not taken back once the world has it, and a private remote never lacks
	// it: 3 of 10 commits to one name a private word. So it is refused wherever the remote is not proven private.
	if localFolder(*url) || *commit != "" { // Nor has this commit words yet.
		words = nil
	}
	for _, one := range words {
		if len(scanLeakContent(one.field, "", "", []byte(one.text), secrets, secretPrefilters, nil, nil)) > 0 {
			if note().held[one.object] {
				published[one.object] = true
			} else if localAllowed {
				notedLocal++
				notedDetails = append(notedDetails, fmt.Sprintf("%.12s: SECRET: a credential shape in its %s; %s", one.object, one.field, one.cure()))
				addCheck(&notedChecks, "leak")
			} else {
				refusedLines = append(refusedLines, fmt.Sprintf("REFUSED by: leak, %.12s: SECRET: a credential shape in its %s, %s", one.object, one.field, one.cure()))
				addCheck(&refusedChecks, "leak")
			}
		}
		if n := needleLines(addedFile{added: strings.Split(one.text, "\n")}, needles); n > 0 {
			if mayNoteWords || localAllowed {
				notedWords++
				notedDetails = append(notedDetails, fmt.Sprintf("%.12s: PRIVATE_NEEDLE: a private needle in its %s — not own name (commit and tag messages are never exempted); %s", one.object, one.field, one.cure()))
				addCheck(&notedChecks, "export-private-names")
			} else {
				refusedLines = append(refusedLines, fmt.Sprintf("REFUSED by: export-private-names, %.12s: PRIVATE_NEEDLE: a private needle in its %s — not own name (commit and tag messages are never exempted), %s", one.object, one.field, one.cure()))
				addCheck(&refusedChecks, "export-private-names")
			}
		}
		if !named {
			continue
		}
		n := 0
		for _, times := range privateAdded(one.field, "", one.text, policy.names, policy.parts, host) {
			n += times
		}
		if n > 0 {
			if mayNoteWords || localAllowed {
				notedWords++
				notedDetails = append(notedDetails, fmt.Sprintf("%.12s: EXPORT_PRIVATE_NAMES: %d private name(s) in its %s; %s", one.object, n, one.field, one.cure()))
				addCheck(&notedChecks, "export-private-names")
			} else {
				refusedLines = append(refusedLines, fmt.Sprintf("REFUSED by: export-private-names, %.12s: EXPORT_PRIVATE_NAMES: %d private name(s) in its %s, %s", one.object, n, one.field, one.cure()))
				addCheck(&refusedChecks, "export-private-names")
				if !strings.HasPrefix(one.field, "tag ") {
					nameHolders[one.object] = true
				}
			}
		}
	}
	if len(published) > 0 {
		extraNotes = append(extraNotes, fmt.Sprintf("leak: %d commit(s) with a finding not judged, an approved upstream (judge.attribution_upstreams) has published them", len(published)))
	}
	// Print refusing lines FIRST, then what was only noted, then extra notes, then footer.
	for _, line := range refusedLines {
		fmt.Fprintln(w, line)
	}
	if outgoing > 1 && len(nameHolders) > 0 {
		ids := make([]string, 0, len(nameHolders))
		for id := range nameHolders {
			ids = append(ids, fmt.Sprintf("%.12s", id))
		}
		slices.Sort(ids)
		fmt.Fprintf(w, "outgoing commits that still add a refused name: %s — a later commit that only removes it does not help; rewrite each of them without it\n", strings.Join(ids, ", "))
	}
	if behind != "" && len(refusedLines) > 0 {
		fmt.Fprintln(w, behind)
	}
	if len(barred) > 0 && !hasOwn && !world {
		fmt.Fprintf(w, "private names not marked as a project in this host's private names file (%s): %d, which no remote gets%s\n", nameMarksKey, len(barred), marksSaid)
	}
	totalOwn := ownLines + ownExtraLines
	notedTotal := totalOwn + notedHostPaths + notedProjectNames + notedWords + notedLocal
	if notedTotal > 0 {
		var parts []string
		if totalOwn > 0 {
			parts = append(parts, fmt.Sprintf("%d own name (%s)", totalOwn, strings.Join(ownWhys, ", ")))
		}
		if notedHostPaths > 0 {
			parts = append(parts, fmt.Sprintf("%d host path(s)", notedHostPaths))
		}
		if notedProjectNames > 0 {
			parts = append(parts, fmt.Sprintf("%d project private name(s)", notedProjectNames))
		}
		if notedWords > 0 {
			parts = append(parts, fmt.Sprintf("%d in commit/tag words", notedWords))
		}
		if notedLocal > 0 {
			allowed := "allowed to local folder"
			if *commit != "" {
				allowed = "nobody else reads"
			}
			parts = append(parts, fmt.Sprintf("%d finding(s) %s", notedLocal, allowed))
		}
		if len(parts) == 1 {
			fmt.Fprintf(w, "noted, not refused: %s\n", parts[0])
		} else {
			fmt.Fprintf(w, "noted, not refused: %d (%s)\n", notedTotal, strings.Join(parts, ", "))
		}
		if ownLines > 0 && len(refusedLines) == 0 {
			fmt.Fprintf(w, "OWN_NAME: %d added line(s) hold this repository's own name (%s), which only a remote proven private gets\n", ownLines, strings.Join(ownWhys, ", "))
		}
		for _, line := range notedDetails {
			fmt.Fprintln(w, line)
		}
		if notedWords > 0 {
			fmt.Fprintf(w, "%d of these are in what commits and tags say of themselves, which only a remote that is not proven private refuses\n", notedWords)
		}
	}
	for _, line := range extraNotes {
		fmt.Fprintln(w, line)
	}
	if len(refusedChecks) > 0 || len(notedChecks) > 0 {
		if !hasOwn {
			fmt.Fprintf(w, "judged by fleet's defaults, this project has none (%s)\n", defaultSettings)
			switch {
			case audienceErr != nil:
				fmt.Fprintf(w, "its %s cannot be read\n", audienceKey)
			case *commit != "" && localAllowed:
				fmt.Fprintf(w, "named, not refused: its %s is LOCAL, or it has none and no remote\n", audienceKey)
				return exitPass
			case *commit != "":
			case localAllowed:
				fmt.Fprintf(w, "named, not refused: its %s is LOCAL and the push goes to a folder on this machine\n", audienceKey)
				return exitPass
			case audience == "LOCAL":
				fmt.Fprintf(w, "its %s is LOCAL, but this push goes to no folder on this machine, so it is judged like any other\n", audienceKey)
			case audience == "TEAM":
			case audience == "":
				if unprovenRemote {
					fmt.Fprintf(w, "audience not declared: the project's owner says once, for the whole repository, who reads it (git config --local %s TEAM, or WORLD); a private project's TEAM changes nothing: its remote is not proven private\n", audienceKey)
				} else {
					fmt.Fprintf(w, "audience not declared: the project's owner says once, for the whole repository, who reads it (git config --local %s TEAM, or WORLD); a private project's TEAM changes nothing: the remote's visibility decides\n", audienceKey)
				}
			case audience != "WORLD":
				fmt.Fprintf(w, "its %s is none of LOCAL, TEAM and WORLD\n", audienceKey)
			}
		}
		failed := refusedChecks
		if len(failed) == 0 {
			failed = notedChecks
		}
		fmt.Fprintf(w, "failed checks: %s\n", strings.Join(failed, " "))
		if len(refusedLines) > 0 {
			return exitFound
		}
		return exitFoundNoted
	}
	return exitPass
}

// readRemoteRefs reads a live `ls-remote` snapshot written by shared-history earlier in the same pre-push hook,
// verifying the exact remote URL header and filtering to refs/heads/* and refs/tags/* (matching `ls-remote --heads --tags`).
// Returns (nil, false) on any missing file, URL mismatch, or malformed line so the caller falls back to live askRemote.
func readRemoteRefs(path, address string) (ids []string, answered bool) {
	if path == "" || address == "" || strings.ContainsAny(address, "\r\n") {
		return nil, false
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, false
	}
	lines := strings.Split(strings.TrimSuffix(string(raw), "\n"), "\n")
	if len(lines) == 0 || lines[0] != "# ls-remote-ok "+address {
		return nil, false
	}
	for _, row := range lines[1:] {
		if row == "" || strings.HasPrefix(row, "# ") {
			continue
		}
		id, ref, ok := strings.Cut(row, "\t")
		if !ok || !isHex(id) || ref == "" {
			return nil, false
		}
		if strings.HasPrefix(ref, "refs/heads/") || strings.HasPrefix(ref, "refs/tags/") {
			ids = append(ids, id)
		}
	}
	return ids, true
}

// askRemote is each object the remote's branches and tags name, by the remote's own word, and whether it gave one. A test that
// describes a remote without making one puts its own here.
var askRemote = func(root, address string) (ids []string, answered bool) {
	ctx, done := context.WithTimeout(context.Background(), remoteWait)
	defer done()
	cmd := exec.CommandContext(ctx, "git", "-C", root, "ls-remote", "--heads", "--tags", "--", address)
	cmd.Env = append(os.Environ(), "GIT_TERMINAL_PROMPT=0") // Not newGitCmd's: the login may stand in the user's own config.
	cmd.WaitDelay = time.Second
	out, err := cmd.Output()
	if err != nil {
		return nil, false
	}
	for _, row := range strings.Split(string(out), "\n") {
		if id, _, ok := strings.Cut(row, "\t"); ok && isHex(id) {
			ids = append(ids, id)
		}
	}
	return ids, true
}

type upstreamSaid struct {
	held   map[string]bool
	behind string
}

// upstreamHeld is each outgoing commit that a live branch or tag of an approved upstream holds. Which remote is one, and what it
// holds, is the guard program's word (fleetd-gates commitguard upstream.rs), asked once a finding stands. No word is none, and so
// is any word but object ids or the one `# behind` word. Read without replacement objects, which can hang a commit of ours under
// the upstream's.
func upstreamHeld(root, guard, remote, url string, revs []string) upstreamSaid {
	none := upstreamSaid{}
	if guard == "" || remote == "" {
		return none
	}
	ctx, done := context.WithTimeout(context.Background(), remoteWait+10*time.Second)
	defer done()
	ask := exec.CommandContext(ctx, guard, "commit-guard", "upstream-tips", remote, cmp.Or(url, remote))
	ask.Dir = root
	ask.WaitDelay = time.Second
	said, err := ask.CombinedOutput()
	if err != nil {
		return none
	}
	var behind string
	var tips []string
	for _, line := range strings.Split(strings.TrimSpace(string(said)), "\n") {
		line = strings.TrimSpace(line)
		switch {
		// The guard's own word for what this clone has not fetched (upstream.rs BEHIND): the sentence after it stands as it is said.
		case strings.HasPrefix(line, "# behind "):
			behind = strings.TrimPrefix(line, "# behind ")
		case isHex(line):
			tips = append(tips, line)
		default:
			return none
		}
	}
	ours := append(slices.Clone(revs), tips...)
	for i, tip := range tips {
		ours[len(revs)+i] = "^" + tip
	}
	if len(tips) == 0 {
		return upstreamSaid{behind: behind}
	}
	held := map[string]bool{}
	for _, read := range []struct {
		revs   []string
		theirs bool
	}{{revs, true}, {ours, false}} {
		list := newGitCmd(root, "--no-replace-objects", "rev-list", "--ignore-missing", "--stdin")
		list.Stdin = strings.NewReader(strings.Join(read.revs, "\n") + "\n")
		out, err := list.Output()
		if err != nil {
			return none
		}
		for _, id := range strings.Fields(string(out)) {
			held[id] = read.theirs
		}
	}
	return upstreamSaid{held: held, behind: behind}
}

// remoteWait bounds the one question to the remote; the push that follows talks to it anyway.
const remoteWait = 20 * time.Second

// notedKinds is the one table of what a push to a proven private remote is told of and not refused for: a
// finding's code, and what its token must be. The token of a name is the name. A code that is not in it refuses,
// and so does a token that fails: a private remote has readers too, and a pattern knows a home folder or a private
// network's address, not whose it is. A private name marked as a project is in it, a box's too; a person's, one
// without a mark, and a box that only a pattern knows are not. So is a needle that is the repository's own name
// (ownNames).
var notedKinds = map[string]func(token string, me hostProof) bool{
	"OWN_NAME":             func(string, hostProof) bool { return true },
	"EXPORT_PRIVATE_NAMES": func(name string, me hostProof) bool { return me.marks[name] == markProject },
	"HOST_PATH": func(token string, me hostProof) bool { // This host's own.
		return me.name != "" && slices.Contains([]string{"/home/" + me.name, "/Users/" + me.name, "/work/" + me.uid}, token)
	},
}

func isNoted(code, token string, me hostProof) bool {
	may := notedKinds[code]
	return may != nil && may(token, me)
}

// hostProof is what this host can prove of a token: the account this program runs as, by the system's own table of users, and
// the mark of each private name.
type hostProof struct {
	name, uid string
	marks     map[string]string
}

// nameMarksKey is the marks in the host's private names file, one for a word and for every project on this host. A row is
// "<id>": "project" or "person"; the id is an allow row's, the first 8 to 64 hex digits of the lower-cased word's sha256.
const (
	nameMarksKey = "private-name-kinds"
	markProject  = "project"
	markPerson   = "person"
)

// jsonSections is a JSON object's values by key, each of them where a key stands more than once: a map keeps the last alone.
func jsonSections(raw []byte) (map[string][]json.RawMessage, bool) {
	in := json.NewDecoder(strings.NewReader(string(raw)))
	if open, _ := in.Token(); !json.Valid(raw) || open != json.Delim('{') {
		return nil, false
	}
	sections := map[string][]json.RawMessage{}
	for in.More() {
		key, _ := in.Token()
		var value json.RawMessage
		if in.Decode(&value) != nil {
			return nil, false
		}
		name, _ := key.(string)
		sections[name] = append(sections[name], value)
	}
	return sections, true
}

// publicReposKey is the live setting that names the owner/repo slugs the world reads; none by default.
const publicReposKey = "judge.public_repos"

// listedPublic is the slug a push's address names, if this host's live settings call it public; else "".
func listedPublic(url string) string {
	raw, err := os.ReadFile(filepath.Join(fleetHome(), "_global", "settings.json"))
	if err != nil {
		return ""
	}
	var live map[string]json.RawMessage
	if json.Unmarshal(raw, &live) != nil || live[publicReposKey] == nil {
		return ""
	}
	slugs, ok := applyIdentitiesLayer(nil, live[publicReposKey])
	if !ok {
		return ""
	}
	at := strings.FieldsFunc(strings.TrimSuffix(strings.TrimRight(url, "/"), ".git"), func(r rune) bool { return r == '/' || r == ':' })
	if len(at) < 2 {
		return ""
	}
	slug := strings.Join(at[len(at)-2:], "/")
	for _, s := range slugs {
		if strings.EqualFold(strings.TrimSpace(s), slug) {
			return slug
		}
	}
	return ""
}

// namesFile says whether the host's private names file holds a list, an empty one too, else why not. Broken is a file that is
// there and does not read as one: the push stops. A box may have no file, or one without a list: then nobody looked.
func namesFile(l LeakSettings, file string) (listed bool, why string, broken bool) {
	raw, err := os.ReadFile(file)
	switch {
	case os.IsNotExist(err):
		return false, "it is missing", false
	case err != nil:
		return false, "cannot be read", true
	}
	doc, ok := jsonSections(raw)
	if !ok || !utf8.Valid(raw) {
		return false, "is not a JSON object", true
	}
	for _, key := range l.NamesKeys {
		if len(doc[key]) > 1 {
			return false, "holds one list more than once", true
		}
		for _, value := range doc[key] {
			var one string
			var many []*string // Not []string, which takes a null for "".
			if string(value) == "null" || json.Unmarshal(value, &one) != nil && json.Unmarshal(value, &many) != nil || slices.Contains(many, nil) {
				return false, "holds a list that is not a name or a list of names", true
			}
			for _, name := range append(many, &one) {
				if strings.TrimSpace(*name) != "" && !word.MatchString(*name) {
					return false, "holds a name without a letter or a digit", true
				}
			}
			listed = true
		}
	}
	if !listed {
		return false, "it holds no list", false
	}
	return true, "", false
}

// nameMarks is each name's mark, none for a name without one, and what to say of marks that mark nothing. Rows that do not
// agree on a name leave it without a mark, and so does a row with another word than the two.
func nameMarks(file string, names []string) (marks map[string]string, said string) {
	raw, err := os.ReadFile(file)
	doc, ok := jsonSections(raw)
	if err != nil || !ok {
		return nil, "; the file does not read, so it marks nothing"
	}
	rows := doc[nameMarksKey]
	if len(rows) == 0 {
		return nil, "; it holds no marks"
	}
	if len(rows) > 1 {
		return nil, "; its marks stand there more than once, so they mark nothing"
	}
	in := json.NewDecoder(strings.NewReader(string(rows[0]))) // Not a map: that drops one of two rows with the same id.
	if open, err := in.Token(); err != nil || open != json.Delim('{') {
		return nil, "; its marks are not {id: mark}, so they mark nothing"
	}
	marks, broken := map[string]string{}, 0
	for in.More() {
		key, err := in.Token()
		var value any
		if err != nil || in.Decode(&value) != nil {
			return nil, "; its marks do not read, so they mark nothing"
		}
		id, _ := key.(string)
		mark, _ := value.(string)
		whole := len(id) >= 8 && len(id) <= 64 && isHex(id)
		if !whole || mark != markProject && mark != markPerson {
			mark = ""
			broken++
		}
		for _, name := range names {
			if !whole || !strings.EqualFold(id, leakIDRaw(name, len(id))) {
				continue
			}
			if had, ok := marks[name]; ok && had != mark {
				mark = ""
			}
			marks[name] = mark
		}
	}
	if broken > 0 {
		said = fmt.Sprintf("; %d row(s) there mark nothing: each needs an id of 8 to 64 hex digits and the word %s or %s", broken, markProject, markPerson)
	}
	return marks, said
}

// countNameMarks says how many of this host's private names have which mark, never which. Its one argument is the settings file.
func countNameMarks(args []string, w io.Writer) int {
	if len(args) != 1 {
		fmt.Fprintln(w, "usage: checks --name-marks SETTINGS")
		return exitError
	}
	s, err := loadScanSettings(args[0])
	if err != nil {
		fmt.Fprintln(w, "not counted: the settings do not read")
		return exitError
	}
	file := editNamesPath(s.Leak)
	names, _ := readPrivateNames(s.Leak, file)
	if _, _, broken := namesFile(s.Leak, file); broken || len(names) == 0 {
		fmt.Fprintln(w, "not counted: this host's private names do not read")
		return exitError
	}
	marks, said := nameMarks(file, names)
	count := map[string]int{}
	for _, name := range names {
		count[marks[name]]++
	}
	fmt.Fprintf(w, "%d private name(s): %d project, %d person, %d without a mark%s\n", len(names), count[markProject], count[markPerson], count[""], said)
	return exitPass
}

// ownAccount is empty when the table does not hold it. LookupId and not Current, which falls back to what $USER says.
func ownAccount() hostProof {
	u, err := user.LookupId(strconv.Itoa(os.Getuid()))
	if err != nil {
		return hostProof{}
	}
	return hostProof{name: u.Username, uid: u.Uid}
}

// localFolder says whether a push's address is a folder on this machine, by git's own forms for one.
func localFolder(url string) bool {
	folder := strings.TrimPrefix(url, "file://")
	at, err := os.Stat(folder)
	return filepath.IsAbs(folder) && err == nil && at.IsDir()
}

// masker holds what the push's scan may not say: its words are pasted into rooms and issues.
type masker struct {
	names   []string
	parts   [][]string
	needles []string
	leak    LeakSettings
}

// shown is a path or a message as it may be printed: each private name, needle and leak pattern's token (an address, a home
// folder) as its kind. Every print of the push's scan that holds a word it did not write itself goes through it.
func (m masker) shown(text string) string {
	spans := nameMasks(text, m.names, m.parts)
	low := asciiLower(text)
	for _, needle := range m.needles {
		for from := 0; ; {
			at := strings.Index(low[from:], needle)
			if at < 0 {
				break
			}
			spans = append(spans, maskSpan{from + at, from + at + len(needle), "<private-needle>"})
			from += at + 1
		}
	}
	for _, p := range m.leak.Patterns {
		for _, at := range p.re.FindAllStringSubmatchIndex(text, -1) {
			at = at[len(at)-2:] // The token is the pattern's one group, else its whole match.
			if tok := text[at[0]:at[1]]; !synthetic(tok, m.leak.Synthetic[p.Class]) && !systemdUnit(tok) {
				spans = append(spans, maskSpan{at[0], at[1], "<" + p.Class + ">"})
			}
		}
	}
	return maskSpans(text, spans)
}

// pushNeedles is this host's private needles as the commit's rung reads them (rail_private_name.rs needles and own_address:
// the same file, less the author's own address), or why they were not read. An empty file says the host has none.
func pushNeedles(root string) (needles []string, why string) {
	file := os.Getenv("FAB_PRIVATE_NEEDLES")
	if file == "" {
		home := os.Getenv("FLEET_HOME")
		if home == "" {
			home = filepath.Join(os.Getenv("HOME"), ".fleet")
		}
		file = filepath.Join(home, "_global", "private-needles.txt")
	}
	raw, err := os.ReadFile(file)
	switch {
	case os.IsNotExist(err):
		return nil, "file is missing"
	case err != nil || !utf8.Valid(raw):
		return nil, "file cannot be read"
	}
	_, own := splitIdent(authorIdent(root))
	for _, n := range strings.Split(string(raw), "\n") {
		n = strings.ToLower(strings.TrimSpace(n))
		if n != "" && !strings.HasPrefix(n, "#") && n != strings.ToLower(strings.TrimSpace(own)) {
			needles = append(needles, n)
		}
	}
	return needles, ""
}

// ownNames is what a repository calls itself, mapped to why each name belongs to it, as the commit's rung reads it
// (rail_private_name.rs own_names_at): its name in this host's project registry, the last part and full owner/name slug
// of its origin's address, and by its manifests in base the names of its top package.json and Cargo.toml and the one scope
// its packages share. None where its audience is any word but LOCAL and TEAM; the caller asks for none before a repository
// is made public, nor for one with settings of its own.
func ownNames(root string, base Tree) (own map[string]string, disabledWhy string) {
	audience, _, err := ownConfig(root, audienceKey)
	if audience = strings.ToUpper(strings.TrimSpace(audience)); err != nil || audience != "" && audience != "LOCAL" && audience != "TEAM" {
		return nil, "repository audience is not private"
	}
	own = map[string]string{}
	add := func(why string, names ...string) {
		for _, name := range names {
			if name = strings.ToLower(strings.TrimSpace(name)); name != "" {
				if _, exists := own[name]; !exists {
					own[name] = why
				}
			}
		}
	}
	add("registry project name", registeredProject(fleetHome(), root))
	addOrigin := func(url, slug string) {
		trimmed := strings.TrimSuffix(strings.TrimRight(url, "/"), ".git")
		add("origin repository name", trimmed[strings.LastIndexAny(trimmed, "/:")+1:])
		add("origin owner/name slug", slug)
	}
	// origin's address, else that of the one remote there is, whatever it is called.
	// If that address is a local git repository (e.g. a --shared clone), follow one hop only.
	if entries, rerr := localRemoteConfig(root); rerr == nil {
		if url, set, err := primaryRemoteURL(root, entries); err == nil && set {
			if slug := originSlug(url); slug != "" {
				addOrigin(url, slug)
			} else if parent := localRemoteRepo(root, url); parent != "" {
				pAud, _, pErr := ownConfig(parent, audienceKey)
				if pAud = strings.ToUpper(strings.TrimSpace(pAud)); pErr != nil || pAud != "" && pAud != "LOCAL" && pAud != "TEAM" {
					return nil, "repository audience is not private"
				}
				pEntries, pRErr := localRemoteConfig(parent)
				if pRErr != nil || slices.ContainsFunc(pEntries, func(e [2]string) bool { return listedPublic(e[1]) != "" }) {
					return nil, "repository has a public remote"
				}
				add("registry project name", registeredProject(fleetHome(), parent))
				if hopURL, hopSet, hopErr := primaryRemoteURL(parent, pEntries); hopErr == nil && hopSet {
					if slug := originSlug(hopURL); slug != "" {
						addOrigin(hopURL, slug)
					} else {
						addOrigin(url, "")
					}
				} else {
					addOrigin(url, "")
				}
			} else {
				addOrigin(url, "")
			}
		}
	}
	if raw, ok, _ := readOptional(base, "package.json"); ok {
		var top map[string]json.RawMessage
		topName := ""
		if json.Unmarshal(raw, &top) == nil {
			_ = json.Unmarshal(top["name"], &topName)
		}
		add("package.json name", strings.Split(strings.TrimPrefix(topName, "@"), "/")...)
		add("shared package scope", sharedPackageScope(base, packageScope(topName)))
	}
	if raw, ok, _ := readOptional(base, "Cargo.toml"); ok {
		table := ""
		for _, line := range strings.Split(string(raw), "\n") {
			line = strings.TrimSpace(line)
			if strings.HasPrefix(line, "[") {
				table = line
			}
			if key, value, ok := strings.Cut(line, "="); ok && table == "[package]" && strings.TrimSpace(key) == "name" {
				if value, quoted := strings.CutPrefix(strings.TrimSpace(value), `"`); quoted {
					value, _, _ = strings.Cut(value, `"`)
					add("Cargo.toml package name", value)
				}
				break
			}
		}
	}
	return own, ""
}

// localRemoteConfig returns all local remote.*.{url,pushurl} key/value pairs of root (empty when none are set).
func localRemoteConfig(root string) ([][2]string, error) {
	cmd := newGitCmd(root, "config", "--local", "--get-regexp", `^remote\..*\.(push)?url$`)
	cmd.Env = slices.DeleteFunc(cmd.Env, func(v string) bool { return strings.HasPrefix(v, "GIT_CONFIG=") })
	out, err := cmd.Output()
	if exit := (*exec.ExitError)(nil); errors.As(err, &exit) && exit.ExitCode() == 1 {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	var entries [][2]string
	for _, line := range strings.Split(strings.TrimSpace(string(out)), "\n") {
		if k, v, ok := strings.Cut(line, " "); ok {
			entries = append(entries, [2]string{k, v})
		}
	}
	return entries, nil
}

// primaryRemoteURL returns remote.origin.url if set in root's local config, else the sole remote.*.url entry.
func primaryRemoteURL(root string, entries [][2]string) (string, bool, error) {
	url, set, err := ownConfig(root, "remote.origin.url")
	if err != nil || set {
		return url, set, err
	}
	var urls []string
	for _, e := range entries {
		if strings.HasSuffix(e[0], ".url") {
			urls = append(urls, e[1])
		}
	}
	if len(urls) == 1 {
		return urls[0], true, nil
	}
	return "", false, nil
}

// localRemoteRepo resolves rawURL to a verified local git repository root (worktree or bare) for a single-hop
// own-name lookup (e.g. a --shared clone whose origin is a local path). Returns "" for hosted URLs or non-repo dirs.
// rail_private_name.rs local_remote_repo asks the same.
func localRemoteRepo(root, rawURL string) string {
	url := strings.TrimSpace(rawURL)
	if url == "" || originSlug(url) != "" || (strings.Contains(url, ":") && !strings.HasPrefix(url, "file://")) {
		return ""
	}
	local := strings.TrimPrefix(url, "file://")
	if local == "" {
		return ""
	}
	path := local
	if !filepath.IsAbs(path) {
		path = filepath.Join(root, local)
	}
	info, err := os.Stat(path)
	if err != nil || !info.IsDir() {
		return ""
	}
	real, err := filepath.EvalSymlinks(path)
	if err != nil {
		return ""
	}
	real, err = filepath.Abs(real)
	if err != nil {
		return ""
	}
	for _, flag := range []string{"--show-toplevel", "--absolute-git-dir"} {
		out, err := git(path, "rev-parse", flag)
		if err != nil {
			continue
		}
		cand := strings.TrimSuffix(out, "\n")
		if resolved, err := filepath.EvalSymlinks(cand); err == nil {
			if abs, err := filepath.Abs(resolved); err == nil && abs == real {
				return path
			}
		}
	}
	return ""
}

// originSlug returns the lowercased owner/name slug of a hosted remote URL (https://host/owner/repo.git or
// git@host:owner/repo.git), or "" for local paths, file://, malformed URLs, or single-segment paths.
// Never returns bare owner. rail_private_name.rs origin_slug asks the same.
func originSlug(raw string) string {
	url := strings.TrimSpace(raw)
	if url == "" {
		return ""
	}
	for _, r := range url {
		if r <= 32 || r == ' ' || r == '\t' || r == '\n' || r == '\r' {
			return ""
		}
	}
	var host, path string
	if scheme, rest, ok := strings.Cut(url, "://"); ok {
		switch scheme {
		case "https", "http", "ssh", "git":
		default:
			return ""
		}
		if strings.ContainsAny(rest, "?#") {
			return ""
		}
		authority, p, ok := strings.Cut(rest, "/")
		if !ok {
			return ""
		}
		hostport := authority
		if idx := strings.LastIndex(authority, "@"); idx >= 0 {
			hostport = authority[idx+1:]
		}
		host = hostport
		if idx := strings.LastIndex(hostport, ":"); idx >= 0 {
			port, err := strconv.Atoi(hostport[idx+1:])
			if err != nil || port <= 0 || port >= 65536 {
				return ""
			}
			host = hostport[:idx]
		}
		path = p
	} else {
		head, p, ok := strings.Cut(url, ":")
		if !ok || strings.Count(head, "@") > 1 || p == "" || strings.ContainsAny(p, "?#") {
			return ""
		}
		if user, h, ok := strings.Cut(head, "@"); ok {
			if user == "" || strings.ContainsAny(user, "/:") {
				return ""
			}
			host = h
		} else {
			host = head
		}
		path = p
	}
	if host == "" || strings.Contains(host, "/") {
		return ""
	}
	for i := 0; i < len(host); i++ {
		c := host[i]
		ok := (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '.' || c == '-'
		if !ok {
			return ""
		}
	}
	path = strings.TrimSuffix(strings.Trim(path, "/"), ".git")
	parts := strings.Split(path, "/")
	if len(parts) < 2 {
		return ""
	}
	for _, part := range parts {
		if part == "" || part == "." || part == ".." {
			return ""
		}
		for i := 0; i < len(part); i++ {
			c := part[i]
			ok := (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '_' || c == '.' || c == '~' || c == '-'
			if !ok {
				return ""
			}
		}
	}
	return strings.ToLower(strings.Join(parts, "/"))
}

// packageScope returns the @scope of a package's top-level "name" ("@scope/pkg" -> "scope"), or "" when unscoped/malformed.
func packageScope(name string) string {
	rest, ok := strings.CutPrefix(strings.TrimSpace(name), "@")
	if !ok {
		return ""
	}
	scope, pkg, ok := strings.Cut(rest, "/")
	scope, pkg = strings.TrimSpace(scope), strings.TrimSpace(pkg)
	if !ok || scope == "" || pkg == "" {
		return ""
	}
	return strings.ToLower(scope)
}

func sharedPackageScope(base Tree, topScope string) string {
	files, err := base.Files("")
	if err != nil {
		return ""
	}
	var pkgs []string
	for _, path := range files {
		if strings.HasSuffix(path, "/package.json") && strings.Count(path, "/") <= 2 {
			pkgs = append(pkgs, path)
		}
	}
	_ = preloadTree(base, pkgs)
	var scopes []string
	if topScope != "" {
		scopes = append(scopes, topScope)
	}
	scoped, without := 0, 0
	for _, path := range pkgs {
		raw, err := base.Read(path)
		if err != nil {
			return ""
		}
		var doc map[string]json.RawMessage
		var name string
		if json.Unmarshal(raw, &doc) != nil || len(doc["name"]) == 0 || json.Unmarshal(doc["name"], &name) != nil {
			return ""
		}
		scope := packageScope(name)
		if scope == "" {
			without++
			continue
		}
		scoped++
		if !slices.Contains(scopes, scope) {
			scopes = append(scopes, scope)
			if len(scopes) > 1 {
				return ""
			}
		}
	}
	if len(scopes) == 1 && (without == 0 || scoped > without) {
		return scopes[0]
	}
	return ""
}

func hideInOwn(low, needle string, own map[string]string) string {
	if needle == "" || len(own) == 0 {
		return low
	}
	word := func(i int) bool {
		if i < 0 || i >= len(low) {
			return false
		}
		c := low[i]
		return c >= 'a' && c <= 'z' || c >= '0' && c <= '9' || c == '-' || c == '_' || c >= 0x80
	}
	out := []byte(low)
	for name := range own {
		for at := 0; at+len(name) <= len(low); at++ {
			end := at + len(name)
			if low[at:end] != name || word(at-1) || word(end) {
				continue
			}
			for hit := at; hit+len(needle) <= end; hit++ {
				if low[hit:hit+len(needle)] == needle {
					for i := hit; i < hit+len(needle); i++ {
						out[i] = 1
					}
				}
			}
		}
	}
	return string(out)
}

// classifyNeedleLines splits added lines (and a new file's path) carrying needles into own-name hits (with distinct
// reasons in order) and non-own needle hits.
func classifyNeedleLines(f addedFile, needles []string, own map[string]string) (ownHits int, ownWhys []string, foreignHits int) {
	lines := f.added
	if f.newName() {
		lines = append(slices.Clone(lines), f.path)
	}
	for _, line := range lines {
		low := asciiLower(line)
		hitOwn, hitForeign := false, false
		for _, needle := range needles {
			if !strings.Contains(low, needle) {
				continue
			}
			if why, ok := own[needle]; ok {
				hitOwn = true
				if !slices.Contains(ownWhys, why) {
					ownWhys = append(ownWhys, why)
				}
			} else if len(own) > 0 && !strings.Contains(hideInOwn(low, needle, own), needle) {
				hitOwn = true
				const inside = "inside the repository's own name"
				if !slices.Contains(ownWhys, inside) {
					ownWhys = append(ownWhys, inside)
				}
			} else {
				hitForeign = true
			}
		}
		if hitOwn {
			ownHits++
		}
		if hitForeign {
			foreignHits++
		}
	}
	return ownHits, ownWhys, foreignHits
}

// needleLines counts the added lines that hold a needle, in any ASCII case and inside a longer word too, and a new file's path.
func needleLines(f addedFile, needles []string) int {
	lines := f.added
	if f.newName() {
		lines = append(slices.Clone(lines), f.path)
	}
	n := 0
	for _, line := range lines {
		line = asciiLower(line)
		if slices.ContainsFunc(needles, func(needle string) bool { return strings.Contains(line, needle) }) {
			n++
		}
	}
	return n
}

var rowPath = regexp.MustCompile(`"path"[ \t]*:[ \t]*"([^"\\]+)"`)

// withoutHeldPaths is the allow file's lines without the paths of files the tree holds: such a path says nothing
// the tree does not, and a file's name is judged where the file is new.
func withoutHeldPaths(tree Tree, lines []string) []string {
	out := slices.Clone(lines)
	for i, line := range out {
		out[i] = rowPath.ReplaceAllStringFunc(line, func(field string) string {
			if _, err := tree.Read(rowPath.FindStringSubmatch(field)[1]); err != nil {
				return field
			}
			return `"path": ""`
		})
	}
	return out
}

// whereHeld is each place in an added file that holds what was refused: the masked path, the line and the kind, never the word.
func whereHeld(f addedFile, shown string, kinds func(line string) []string) (out []string) {
	for i, line := range f.added {
		for _, kind := range kinds(line) {
			out = append(out, fmt.Sprintf("REFUSED: %s:%d carries a private %s", shown, i+1, kind))
		}
	}
	if f.newName() {
		for _, kind := range kinds(f.path) {
			out = append(out, fmt.Sprintf("REFUSED: the name of %s carries a private %s", shown, kind))
		}
	}
	return out
}

// nameKinds is what each refused name in a line is, by its place in the list, once a line.
func nameKinds(line string, policy privatePolicy, refused map[string]int, first []string) (out []string) {
	for _, span := range nameSpansWith(line, policy.names, policy.parts) {
		if refused[policy.names[span.entry-1]] == 0 {
			continue
		}
		if said := fmt.Sprintf("%s; entry %d of the list", entryKind(span.entry, first), span.entry); !slices.Contains(out, said) {
			out = append(out, said)
		}
	}
	return out
}

func entryKind(entry int, first []string) string {
	kind := "project"
	if entry <= len(first) {
		switch strings.ToLower(strings.TrimSpace(first[entry-1])) {
		case "tool":
			kind = "tool"
		case "host", "machine", "seat":
			kind = "host"
		}
	}
	switch kind {
	case "tool":
		return "tool"
	case "host":
		return "host's name"
	default:
		return "project's name"
	}
}

func nameInTrackedPath(tree Tree, refused map[string]int) []string {
	files, err := tree.Files("")
	if err != nil {
		return nil
	}
	var out []string
	for _, path := range files {
		low := strings.ToLower(path)
		for name := range refused {
			if strings.Contains(low, strings.ToLower(name)) {
				out = append(out, path)
				break
			}
		}
	}
	return out
}

// needleKinds is the shape of each needle in a line that is not the repository's own name.
func needleKinds(line string, needles []string, own map[string]string) (out []string) {
	for i, needle := range needles {
		if _, _, foreign := classifyNeedleLines(addedFile{added: []string{line}}, []string{needle}, own); foreign == 0 {
			continue
		}
		kind := "word"
		switch {
		case strings.Contains(needle, "@"):
			kind = "address"
		case strings.Contains(needle, "/") || strings.HasPrefix(needle, "~"):
			kind = "path"
		}
		out = append(out, fmt.Sprintf("needle (%s, entry %d)", kind, i+1))
	}
	return out
}

// pushBase is the tree whose allow rows count for the names a push adds: where the tip left main. The ref's old commit comes
// after it, never before: a lane's own old commit may hold a row its first push added, and that row would admit its second.
// HEAD is the last to ask, since a landing engine's store has none and a checkout may push another branch than its own.
func pushBase(root string, s scanSettings, tip, held string) Tree {
	if main := mainRef(s); main != "" {
		if out, err := git(root, "merge-base", "--end-of-options", tip, main+"^{commit}"); err == nil {
			return GitTree{Root: root, Rev: strings.TrimSpace(out)}
		}
	}
	if held != "" {
		return GitTree{Root: root, Rev: held}
	}
	return editBase(root, s, io.Discard)
}

// hostAllowKey is the repository's own git config key naming its allow file on this host. The commit's rung reads the same key
// by the same rules (rail_private_name.rs allow_rows_at): a published project cannot track the rows for its own public
// subject, since that publishes the list.
const hostAllowKey = "fab.privateNamesAllow"

// audienceKey is the repository's own word on who reads it, for a project without settings of its own. LOCAL means no remote at
// all, and a push has a destination: it has findings named and not refused only where that is a folder on this machine.
const audienceKey = "fab.audience"

// ownSettings says whether the project has a settings file of its own, in one of the trees or on any trunk here; no git
// config loosens that one. What does not read counts as one (rail_private_name.rs a_trunk_holds_policy).
func ownSettings(root string, trees ...Tree) bool {
	trunks, err := git(root, "for-each-ref", "--format=%(objectname)", "refs/heads/main", "refs/heads/master",
		"refs/remotes/**/HEAD", "refs/remotes/**/main", "refs/remotes/**/master")
	if err != nil {
		return true
	}
	for _, rev := range strings.Fields(trunks) {
		trees = append(trees, GitTree{Root: root, Rev: rev + "^{tree}"})
	}
	return slices.ContainsFunc(trees, func(t Tree) bool {
		_, holds, err := readOptional(t, defaultSettings)
		return holds || err != nil
	})
}

// ownConfig is what the repository's own git config says for a key. Only --local is read, so neither git -c, GIT_CONFIG_* nor
// a user-wide setting speaks for it.
func ownConfig(root, key string) (value string, set bool, err error) {
	cmd := newGitCmd(root, "config", "--local", "--get", key)
	cmd.Env = slices.DeleteFunc(cmd.Env, func(v string) bool { return strings.HasPrefix(v, "GIT_CONFIG=") })
	out, err := cmd.Output()
	if exit := (*exec.ExitError)(nil); errors.As(err, &exit) && exit.ExitCode() == 1 {
		return "", false, nil
	}
	return strings.TrimSuffix(string(out), "\n"), err == nil, err
}

// hostAllowRows is the named file, the rows of it that admit a private name, and what to say of a file or a row that admits
// nothing. No key: all empty.
func hostAllowRows(root string, idLen int) (file string, rows []LeakAllow, said string) {
	file, set, err := ownConfig(root, hostAllowKey)
	if err != nil {
		return "", nil, "admits nothing: the repository's git config cannot be read"
	}
	if !set {
		return "", nil, ""
	}
	all, why := readHostAllow(root, file)
	if why != "" {
		return file, nil, "admits nothing: " + why
	}
	for _, v := range all {
		if a, ok := hostRow(v, idLen); ok {
			rows = append(rows, a)
		}
	}
	if n := len(all) - len(rows); n > 0 {
		said = fmt.Sprintf("has %d row(s) that admit nothing: each needs code PRIVATE_NAME, id (or token), path and why", n)
	}
	return file, rows, said
}

// hostRow is a host row as admitted matches it, or false when it admits nothing: the code exactly, a why, a path, and the
// name's id (hex, idLen and at least 8 to 64 long). A token counts only where no id stands. No field is repaired: one with
// blanks around it, or that is no text, is not it. A token's ASCII letters match in either case, any other only itself; a
// path is the file, or a folder ending in "/", case and all. rail_private_name.rs host_row is the same rule; one table tests both.
func hostRow(v any, idLen int) (LeakAllow, bool) {
	row, _ := v.(map[string]any) // Not a LeakAllow: encoding/json takes a key in any case.
	text := func(k string) string {
		s, _ := row[k].(string)
		return s
	}
	whole := func(s string) bool { return s != "" && s == strings.TrimSpace(s) }
	a := LeakAllow{Code: text("code"), Path: text("path"), ID: text("id"), Why: text("why")}
	if a.Code != "PRIVATE_NAME" || !whole(a.Path) || strings.TrimSpace(a.Why) == "" {
		return a, false
	}
	if _, stands := row["id"]; stands {
		return a, len(a.ID) >= max(idLen, 8) && len(a.ID) <= 64 && isHex(a.ID)
	}
	// Matched by its id, since admitted folds a token by Unicode and the commit's rung folds ASCII alone.
	token := text("token")
	sum := sha256.Sum256([]byte(asciiLower(token)))
	a.ID = hex.EncodeToString(sum[:])
	return a, whole(token)
}

// readHostAllow refuses a file in any work tree of the repository, a link's either end included: a commit can publish it.
func readHostAllow(root, file string) ([]any, string) {
	if !filepath.IsAbs(file) {
		return nil, "it is not an absolute path"
	}
	real, err := filepath.EvalSymlinks(file)
	if os.IsNotExist(err) {
		return nil, "it is missing"
	}
	linked, dirErr := filepath.EvalSymlinks(filepath.Dir(file))
	if err != nil || dirErr != nil {
		return nil, "it cannot be read"
	}
	listed, err := git(root, "worktree", "list", "--porcelain", "-z")
	if err != nil {
		return nil, "the repository's work trees cannot be listed"
	}
	trees := []string{root}
	for _, l := range strings.Split(listed, "\x00") {
		if tree, ok := strings.CutPrefix(l, "worktree "); ok {
			trees = append(trees, tree)
		}
	}
	for _, tree := range trees {
		tree, err := filepath.EvalSymlinks(tree)
		if err != nil {
			continue // Its folder is gone, so it holds no file.
		}
		for _, end := range []string{real, linked} {
			if rel, err := filepath.Rel(tree, end); err == nil && rel != ".." && !strings.HasPrefix(rel, "../") {
				return nil, "it is inside this repository's work tree, where a commit can publish it"
			}
		}
	}
	if at, err := os.Stat(real); err != nil || !at.Mode().IsRegular() {
		return nil, "it cannot be read"
	}
	raw, err := os.ReadFile(real)
	if err != nil {
		return nil, "it cannot be read"
	}
	var doc map[string]any
	broken := !utf8.Valid(raw) || json.Unmarshal(raw, &doc) != nil
	rows, ok := doc["rows"].([]any)
	if broken || !ok {
		return nil, "it is malformed: it is not {\"rows\": [...]}"
	}
	return rows, ""
}

// readBlockStateBlobs reads the post-image blob at commit:path for each addedFile whose diff may depend on whole-file
// blockState (multiline comments/strings) to classify HOSTNAME matches, all in one git cat-file --batch call.
func readBlockStateBlobs(root string, files []addedFile, skipDirs []string, l LeakSettings, prefilters []*regexp.Regexp) [][]byte {
	var at []int
	var specs []string
	for i, f := range files {
		if len(f.added) == 0 || inAny(f.path, skipDirs) || f.path == l.AllowFile || strings.ContainsAny(f.path, "\r\n") {
			continue
		}
		if !needsBlockState(f.path, []byte(strings.Join(f.added, "\n")), l, prefilters) {
			continue
		}
		at = append(at, i)
		specs = append(specs, f.commit+":"+f.path)
	}
	if len(specs) == 0 {
		return nil
	}
	blobs, present, err := readGitBatchObjects(root, specs, true)
	if err != nil {
		return nil
	}
	full := make([][]byte, len(files))
	for k, i := range at {
		if present[k] {
			full[i] = blobs[k]
		}
	}
	return full
}

// unquoteDiffPath is a path as git writes it into a diff, quoted and escaped when it holds a special character.
func unquoteDiffPath(rest string) string {
	if strings.HasSuffix(rest, `"`) {
		if i := strings.LastIndex(rest, ` "`); i >= 0 {
			rest = rest[i+1:]
		}
		if plain, err := strconv.Unquote(rest); err == nil {
			rest = plain
		}
	}
	return rest
}

func parseAdded(log string) []addedFile {
	var files []addedFile
	var cur *addedFile
	commit, width, line := "", 0, 0
	own := map[string]int{} // The entries of a merge's own paths, by path, for its patch to be read into.
	header := func(rest string, both bool) {
		if rest = unquoteDiffPath(rest); strings.HasPrefix(rest, "b/") {
			rest = rest[len("b/"):]
		} else if both && len(rest) >= 5 {
			// "a/P b/P": one name when the commit did not rename it, and "rename to" replaces it when it did.
			rest = rest[len(rest)-(len(rest)-5)/2:]
		}
		i, known := own[rest]
		if !known {
			i, files = len(files), append(files, addedFile{commit: commit, path: rest})
		}
		cur, width = &files[i], 0
	}
	for _, text := range strings.Split(log, "\n") {
		switch {
		case strings.HasPrefix(text, "\x01"):
			commit, cur = text[1:], nil
			clear(own)
		case strings.HasPrefix(text, "diff --git "):
			header(text[len("diff --git "):], true)
		case strings.HasPrefix(text, "diff --cc "):
			header(text[len("diff --cc "):], false)
		case cur == nil:
			if head, path, ok := strings.Cut(text, "\t"); ok && strings.HasPrefix(head, "::") &&
				strings.Trim(head[strings.LastIndexByte(head, ' ')+1:], "ACR") == "" {
				path = unquoteDiffPath(path)
				own[path] = len(files)
				files = append(files, addedFile{commit: commit, path: path, created: true})
			}
		case strings.HasPrefix(text, "@@"):
			width = len(text) - len(strings.TrimLeft(text, "@")) - 1
			for _, field := range strings.Fields(text)[1:] {
				if strings.HasPrefix(field, "+") {
					start, _, _ := strings.Cut(field[1:], ",")
					line, _ = strconv.Atoi(start)
					break
				}
			}
		case width == 0 && strings.HasPrefix(text, "deleted file mode ") && cur == &files[len(files)-1]:
			files, cur = files[:len(files)-1], nil
		case width == 0:
			cur.created = cur.created || strings.HasPrefix(text, "new file mode ")
			// With rename detection a pure move has no patch lines, so "rename to" is the only
			// word that says the path is new while its lines came from the file it moved from.
			if to, ok := strings.CutPrefix(text, "rename to "); ok {
				cur.renamed, cur.path = true, unquoteDiffPath(to)
			}
		case len(text) >= width:
			marks := text[:width]
			if slices.Contains([]byte(marks), '-') {
				if marks == strings.Repeat("-", width) {
					cur.removed = append(cur.removed, text[width:])
				}
				continue
			}
			if marks == strings.Repeat("+", width) && line > 0 {
				for len(cur.added) < line-1 {
					cur.added = append(cur.added, "")
				}
				cur.added = append(cur.added, text[width:])
			}
			line++
		}
	}
	return files
}
