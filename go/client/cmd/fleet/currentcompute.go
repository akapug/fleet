package main


import (
	"os"
	"path/filepath"
	"slices"
	"strings"
)

const currentFabClient = "bin/fabclient"

var (
	currentComputeDispatchFlags = []string{"--isolated-network", "--no-snapshot", "--snapshot", "--repo-id", "--patch"}
	currentJobListFlags         = []string{"--submitted-by", "--before", "--json"}
	currentJobCancelFlags       = []string{"--reason"}
	currentKillFlags            = []string{"--reason"}
	currentAgreementFlags       = []string{"--repo-id"}
	currentMaintRebootFlags     = []string{"--ack-drop"}
	parityDispatchFlags      = []string{"--work-kind"}
)

// currentFabClientUsable reports whether tree carries an executable bin/fabclient.
func currentFabClientUsable(tree string) (string, bool) {
	current := filepath.Join(tree, currentFabClient)
	info, err := os.Stat(current)
	return current, err == nil && info.Mode().IsRegular() && info.Mode().Perm()&0o111 != 0
}

func currentFabClientVerb(verb string) bool {
	return verb == "fab book"
}

func currentFabClientCall(args []string) bool {
	if len(args) == 0 {
		return false
	}
	if currentFabClientVerb("fab " + args[0]) {
		return true
	}
	if args[0] == "agreement" && !computeAsksHelp(args[1:]) && carriesAny(args[1:], currentAgreementFlags) {
		return true
	}
	if args[0] == "maint" && !computeAsksHelp(args[1:]) {
		before := args[1:]
		if at := slices.Index(before, "--"); at >= 0 {
			before = before[:at]
		}
		if slices.Contains(before, "reboot") && carriesAny(before, currentMaintRebootFlags) {
			return true
		}
	}
	return false
}

// fabClientBinary returns the executable path and release-relative label for non-compute fab verbs (computeBind,
// execFabc): bin/fabclient when currentFabClientCall(args) is true and bin/fabclient is executable, else bin/fabc-client.
func fabClientBinary(tree string, args []string) (string, string) {
	if currentFabClientCall(args) {
		if current, ok := currentFabClientUsable(tree); ok {
			return current, currentFabClient
		}
	}
	return filepath.Join(tree, fabcBinary), fabcBinary
}

func currentComputeFlagsMatch(verb string, flags []string) bool {
	switch verb {
	case "status":
		return carriesAny(flags, []string{"--waits", "--pass-overs", "--window-min", "--until"})
	case "test", "build", "run":
		if carriesAny(flags, parityDispatchFlags) {
			return true
		}
		return carriesAny(flags, currentComputeDispatchFlags)
	case "job":
		if len(flags) == 0 {
			return false
		}
		switch flags[0] {
		case "list":
			if slices.Contains(flags[1:], "--waiting") || slices.Contains(flags[1:], "--failed") {
				return true
			}
			return carriesAny(flags[1:], currentJobListFlags)
		case "priority":
			return true
		case "log":
			return carriesAny(flags[1:], logFollowFlags)
		case "cancel":
			return carriesAny(flags[1:], currentJobCancelFlags)
		}
	case "kill":
		return carriesAny(flags, currentKillFlags)
	case "log", "logs", "tail":
		return followsLog(flags)
	}
	return false
}

var logFollowFlags = []string{"-f", "--follow"}

// followsLog says whether a `fab log|logs|tail` line follows its job to the end: it names a job and no option but those
// a follow takes. With -n it prints the last lines and ends.
func followsLog(args []string) bool {
	job := false
	for i := 0; i < len(args); i++ {
		switch arg := args[i]; {
		case slices.Contains(logFollowFlags, arg):
		case arg == "--project" || arg == "--client-root":
			i++
		case strings.HasPrefix(arg, "-"):
			return false
		default:
			job = true
		}
	}
	return job
}

// honorsMinCoreSpeed reports whether verb is a compute dispatch verb that honors FAB_MIN_CORE_SPEED.
// Non-dispatch verbs (status, kill, artifacts, capacity, nodes, job, tail, log, logs, jest, js, vitest) never submit
// with a core-speed floor, so FAB_MIN_CORE_SPEED in the environment must not move them off bin/fabc-client.
func honorsMinCoreSpeed(verb string) bool {
	return verb == "test" || verb == "run" || verb == "build"
}

func computeCompiled(tree string, line []string, lookup func(string) string) (string, string) {
	if computeAsksHelp(line[1:]) && slices.Contains(compiledComputeVerbs, line[0]) {
		fabc := filepath.Join(tree, fabcBinary)
		if info, err := os.Stat(fabc); err == nil && info.Mode().IsRegular() && info.Mode().Perm()&0o111 != 0 {
			return fabc, ""
		}
	}
	current, usable := currentFabClientUsable(tree)
	flags := line[1:]
	if at := slices.Index(line, "--"); at >= 0 {
		flags = line[1:at]
	}
	if usable && currentComputeFlagsMatch(line[0], flags) {
		return current, ""
	}
	effectiveLookup := lookup
	if !honorsMinCoreSpeed(line[0]) {
		effectiveLookup = func(name string) string {
			if name == "FAB_MIN_CORE_SPEED" {
				return ""
			}
			return lookup(name)
		}
	}
	binary, why := computeCompiledPrior(tree, line, effectiveLookup)
	if binary == "" && usable {
		return current, ""
	}
	return binary, why
}
