package main

// The words cmdTest's own parser does not own, handed to the one client that does: the package this program links,
// cmd/fabclient, reached through fabclient.Run.
//
// currentcompute.go held the other half of this rule (currentComputeFlagsMatch, for `fab test|build|run`), and deleted with
// it. The half that stayed here is the one verb's help: `fab log|logs|tail JOB --follow` and `fab job log JOB --follow`
// are routes to one held read a job, so their help is served by the route, never by this parser.

import (
	"io"
	"os"
	"os/exec"
	"slices"
	"strings"

	"github.com/akapug/fleet/client/cmd/fabclient"
	"github.com/akapug/fleet/client/internal/byname"
	"github.com/akapug/fleet/client/internal/fabd"
)

// keptOr runs this parser's own verb, unless the line carries a word the one client it links serves: then the package
// takes the whole line. keptHandedOn is what that package answers when the line carries none of keptComputeWords, which
// cannot happen once keptCall has said yes — the sentinel keeps the two halves honest: a call this parser owns never
// reaches the package, and one the package owns never comes back as "not mine".
const keptHandedOn = -1

func keptOr(own func([]string, string) int, verb string, argv []string, kind string) int {
	if !keptHandsOff(verb, argv) {
		return own(argv, kind)
	}
	argv, restore, why := keptScreen(kind, argv)
	if restore != nil {
		defer restore()
	}
	if why != "" {
		return die(why)
	}
	return fabclient.Run(append([]string{defaultKindVerb(kind)}, argv...))
}

// keptScreen is the folder/exec validation cmdTest applies to a `--` command's first word, run before the hand-off
// on the tree the kept client will ship: the patched tree for --patch, the --ref commit, HEAD for --no-snapshot, the
// working tree's tracked state for the snapshot, and nothing for --again, whose tip lives in the job's record and
// cannot be read before the bind. repoDir and the tree are resolved only when the first word's read can reach them
// (keptNeedsTree): a flag is refused without the tree, a program of PATH or a tool the node may hold passes without
// it, so the common `cargo test` pays nothing here. What cannot be resolved passes on doubt, as every check does;
// a flag the client itself would refuse by name is left for it to name. runArgv is argv with a `--patch -` staged
// as a file so the patch can be read twice — once here, once by the client — and restore removes it after the call.
func keptScreen(kind string, argv []string) (runArgv []string, restore func(), why string) {
	runArgv = argv
	at := slices.Index(argv, "--")
	if at < 0 || at+1 >= len(argv) {
		return runArgv, nil, ""
	}
	command := argv[at+1:]
	flags := argv[:at]
	repoFlag, _, repoBad := keptFlagValue(flags, "--repo")
	ref, refFound, refBad := keptFlagValue(flags, "--ref")
	patch, patchFound, patchBad := keptFlagValue(flags, "--patch")
	if repoBad || refBad || patchBad {
		return runArgv, nil, ""
	}
	repoDir, tree := "", ""
	if keptNeedsTree(command[0]) {
		repoDir = repoFlag
		if repoDir == "" {
			repoDir = "."
		}
		if !refFound || isDir(repoDir) {
			top, err := fabd.Git(repoDir, "rev-parse", "--show-toplevel")
			if err != nil {
				return runArgv, nil, notACheckout(repoFlag)
			}
			repoDir = top
		} else {
			repoDir = ""
		}
		tree = keptTree(repoDir, flags, ref, patchFound, patch, &runArgv, &restore)
	}
	readyCall := ""
	if readyWhole(command) {
		readyCall = readyCommand(kind, slices.Concat(flags, command))
	}
	if why := notExecutable(repoDir, tree, command, readyCall); why != "" {
		return runArgv, restore, why
	}
	if why := unrunnable(repoDir, tree, command); why != "" {
		return runArgv, restore, why
	}
	return runArgv, restore, ""
}

// keptNeedsTree says whether the first word's read reaches the tree the job ships: a flag is refused without it, a
// path, a blank or a word no program claims is read against it, and a program of PATH or a tool the node may hold
// passes without it.
func keptNeedsTree(first string) bool {
	if strings.HasPrefix(first, "-") {
		return false
	}
	if strings.Contains(first, "/") || strings.ContainsAny(first, " \t") {
		return true
	}
	if byname.Program(first) {
		return false
	}
	_, err := exec.LookPath(first)
	return err != nil
}

// keptFlagValue is the last "--name VALUE" or "--name=VALUE" of flags, as the client's own needVal reads it; bad is
// a flag with no value, which the client refuses by name and this read leaves to it.
func keptFlagValue(flags []string, name string) (value string, found, bad bool) {
	for i := 0; i < len(flags); i++ {
		if flags[i] == name {
			if i+1 >= len(flags) || strings.HasPrefix(flags[i+1], "--") {
				return "", true, true
			}
			value, found = flags[i+1], true
			i++
			continue
		}
		if v, ok := strings.CutPrefix(flags[i], name+"="); ok {
			value, found = v, true
		}
	}
	return value, found, false
}

// keptFlagHas reports whether flags carries name, as "--name" or "--name=...".
func keptFlagHas(flags []string, name string) bool {
	return slices.ContainsFunc(flags, func(w string) bool { return w == name || strings.HasPrefix(w, name+"=") })
}

// keptTree is the tree-ish the kept client ships, for the first-word read: the patched tree for --patch (base is
// --ref, else HEAD, as the client resolves it), the --ref commit, HEAD for --no-snapshot without --snapshot, the
// job record's for --again ("": unreadable here, the checks pass on doubt), and the working tree's tracked state
// for the snapshot. "" is what cannot be resolved.
func keptTree(repoDir string, flags []string, ref string, patchFound bool, patch string,
	runArgv *[]string, restore *func()) string {
	switch {
	case keptFlagHas(flags, "--again"):
		return ""
	case patchFound:
		base := ref
		if base == "" {
			base = "HEAD"
		}
		var data []byte
		var err error
		if patch == "-" {
			data, *runArgv, *restore, err = keptPatchFile(*runArgv, slices.Index(*runArgv, "--"))
		} else {
			data, err = fabd.ReadPatch(patch, os.Stdin)
		}
		if err != nil {
			return ""
		}
		if _, tree, _, err := fabd.Patched(repoDir, base, data); err == nil {
			return tree
		}
		return ""
	case ref != "":
		if tip, err := fabd.CommitOf(repoDir, ref); err == nil {
			return tip
		}
		return ""
	case keptFlagHas(flags, "--no-snapshot") && !keptFlagHas(flags, "--snapshot"):
		return "HEAD"
	default:
		return keptWorkTree(repoDir)
	}
}

// keptWorkTree is the tree a snapshot ships, as one throwaway commit of the working tree's tracked state — what
// `git stash create` makes — or HEAD's when the tree is clean. The snapshot also ships untracked files this does
// not hold, so a word only they name passes on doubt, as every check here does.
func keptWorkTree(repoDir string) string {
	cmd := exec.Command("git", "-C", repoDir, "stash", "create")
	cmd.Env = append(os.Environ(), "GIT_AUTHOR_NAME=fab", "GIT_AUTHOR_EMAIL=fab@fab",
		"GIT_COMMITTER_NAME=fab", "GIT_COMMITTER_EMAIL=fab@fab", "LC_ALL=C")
	out, err := cmd.Output()
	if err != nil {
		return ""
	}
	if sha := strings.TrimSpace(string(out)); sha != "" {
		return sha
	}
	return "HEAD"
}

// keptPatchFile reads the patch a `--patch -` names on standard input and leaves a file in its place: the argv the
// client is handed names that file, so the client reads the same bytes this read did. restore removes it.
func keptPatchFile(argv []string, at int) (patch []byte, runArgv []string, restore func(), err error) {
	patch, err = io.ReadAll(os.Stdin)
	if err != nil {
		return nil, argv, nil, err
	}
	tmp, err := os.CreateTemp("", "fabc-patch-")
	if err != nil {
		return nil, argv, nil, err
	}
	name := tmp.Name()
	if _, err = tmp.Write(patch); err == nil {
		err = tmp.Close()
	} else {
		tmp.Close()
	}
	if err != nil {
		os.Remove(name)
		return nil, argv, nil, err
	}
	runArgv = slices.Clone(argv)
	for i := 0; i < at; i++ {
		switch {
		case runArgv[i] == "--patch" && i+1 < at && runArgv[i+1] == "-":
			runArgv[i+1] = name
			i++
		case runArgv[i] == "--patch=-":
			runArgv[i] = "--patch=" + name
		}
	}
	return patch, runArgv, func() { os.Remove(name) }, nil
}

// keptComputeWords is the whole of what the kept client serves that cmdTest's own parser does not. `--isolated-network`
// is not here: cmdTest serves it itself (its --isolated-network arm), and `--artifact`, `--input` and
// `--isolated-toolchain` are served here too.
var keptComputeWords = []string{
	"--patch", "--again", "--steps", "--only", "--state", "--hub-port", "--work-kind", "--min-core-speed", "--input-follow-outside",
	"--repo-id", "--snapshot", "--no-snapshot", "--isolated-limits", "--isolated-sockets",
	"--fab-source", "--fab-source-repo", "--fab-source-commit", "--fab-source-tree",
	"--gate-authority", "--gate-request-key", "--gate-expected-tree", "--gate-identity-json",
	"--gate-queue-s", "--gate-execution-s", "--gate-label", "--gate-class",
}

// defaultKindVerb names the verb this cmdTest call is: cmdTest serves test, build and run, and the kept client's own
// grammar takes them the same way (cmd/fabclient's run() dispatches test, build and run alike).
func defaultKindVerb(defaultKind string) string {
	switch defaultKind {
	case "CARGO_BUILD":
		return "build"
	case "BUILD":
		return "run"
	default:
		return "test"
	}
}

// keptCall reports whether a `fab test|build|run` line carries a word the one client it links serves, flags before any
// "--" only: everything past "--" is the job's own command and is never parsed here (cmdTest's own rule).
func keptCall(verb string, argv []string) bool {
	flags := argv
	if at := slices.Index(argv, "--"); at >= 0 {
		flags = argv[:at]
	}
	for _, word := range flags {
		name, _, _ := strings.Cut(word, "=")
		if slices.Contains(keptComputeWords, name) {
			return true
		}
	}
	return false
}

// keptHandsOff reports whether `fab VERB LINE` runs in the package this program links rather than in this parser: a
// compute call carrying a word cmdTest does not own, or a job's follow whose read the routes hold. A help ask is never
// handed on: the page a reader came for is this parser's own (the rule computeCompiled in currentcompute.go held).
func keptHandsOff(verb string, rest []string) bool {
	switch verb {
	case "test", "build", "run":
		return !asksHelp(rest) && keptCall(verb, rest)
	case "job":
		return len(rest) > 0 && rest[0] == "log" && carriesFollow(rest)
	}
	return false
}

// logFollowFlags are the words that make a job's log a follow, which reads to the job's end (the routes hold it).
var logFollowFlags = []string{"-f", "--follow"}

// carriesFollow says whether a `fab job log` line follows the job to its end, whatever else it carries: the linked
// client refuses by name what a follow does not take.
func carriesFollow(args []string) bool {
	return slices.ContainsFunc(args, func(arg string) bool { return slices.Contains(logFollowFlags, arg) })
}
