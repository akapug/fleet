package main

//	fab work install-guard [--repo DIR]...                   what fleetd would write for each repository, and its chain read back
//	fab work install-guard [--repo DIR]... --apply [--profile leak|rail]
//	fab work install-guard --registered [--repos-from FILE] [--apply]
//	                                                          the sweep: every registered checkout (and each line of FILE);
//	                                                          its dry run lists every repository x hook it would rewrite
//	fab work install-guard ... [--downgrade-push-tests]      fleetd's named drop: a leak chain whose kept pre-push still
//	                                                          runs the push-tests rung is refused without it; the dropped
//	                                                          hook is kept as pre-push.push-tests-preimage and logged
//
// ARMED IS READ BACK, never an exit code. After the installer ran, each repository's effective chain is read back
// (verifyGuardChain, current_guardverify.go): exit 0 only when every door is the sealed native guard; not_armed and unknown exit
// 1 with the reason.
//
// REFUSED BY NAME: --restore (it removes hooks; this client deletes nothing it did not create in this call), a profile
// other than leak or rail, and any word this verb does not take. --downgrade-push-tests is passed through verbatim:
// fleetd keeps the dropped pre-push as its rollback preimage and logs the drop, so the word is the ask, never implied.

import (
	"bytes"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
)

const installGuardUsage = "usage: fab work install-guard [--repo DIR]... [--registered] [--repos-from FILE] [--apply [--profile leak|rail]] [--downgrade-push-tests]"

// guardFleetd is the estate's live fleetd, the guard's installer; the hooks it writes run the release it is of. A test plants its own.
var guardFleetd = func() (string, error) {
	home, err := guardFleetHome()
	if err != nil || home == "" {
		return "", fmt.Errorf("the fleet home is UNKNOWN (%v)", err)
	}
	fleetd := filepath.Join(home, "_global", "artifacts", "fleet", "runtime", "live", "bin", "fleetd")
	if info, err := os.Stat(fleetd); err != nil || !info.Mode().IsRegular() || info.Mode().Perm()&0o111 == 0 {
		return "", fmt.Errorf("the fleet home's live release carries no executable %s (%v)", fleetd, err)
	}
	return fleetd, nil
}

// guardInstallRun runs the installer argv with the caller's streams: its exit code, which decides nothing.
var guardInstallRun = func(argv []string, out, errw io.Writer) int {
	cmd := exec.Command(argv[0], argv[1:]...)
	cmd.Stdout, cmd.Stderr = out, errw
	if err := cmd.Run(); err != nil {
		if exit, ok := err.(*exec.ExitError); ok {
			return exit.ExitCode()
		}
		fmt.Fprintf(errw, "fab work install-guard: the guard installer did not run: %v\n", err)
		return -1
	}
	return 0
}

func serveInstallGuard(args []string, call routeCall) routeOutcome {
	return routeOutcome{served: true, exit: installGuard(args, os.Stdout, os.Stderr)}
}

// installGuard is the verb: 0 every repository armed (or a dry run that read every chain), 1 a chain not armed or unknown, 2
// a refused argv.
func installGuard(argv []string, out, errw io.Writer) int {
	var repos, sweep []string
	apply, profile, downgrade := false, "", false
	for i := 0; i < len(argv); i++ {
		switch w := argv[i]; {
		case w == "-h" || w == "--help":
			fmt.Fprintln(out, installGuardUsage)
			return 0
		case w == "--apply":
			apply = true
		case w == "--downgrade-push-tests":
			downgrade = true
		case w == "--registered" || w == "--all-registered":
			sweep = append(sweep, "--registered")
		case (w == "--repo" || w == "--profile" || w == "--repos-from") && i+1 < len(argv):
			switch w {
			case "--repo":
				repos = append(repos, argv[i+1])
			case "--profile":
				profile = argv[i+1]
			default:
				sweep = append(sweep, "--repos-from", argv[i+1])
			}
			i++
		case strings.HasPrefix(w, "--repo="):
			repos = append(repos, strings.TrimPrefix(w, "--repo="))
		case strings.HasPrefix(w, "--profile="):
			profile = strings.TrimPrefix(w, "--profile=")
		case w == "--restore":
			fmt.Fprintln(errw, "fab work install-guard --restore: REFUSED, nothing written: a restore removes hooks, and this client "+
				"deletes nothing it did not create in this call; a repository's own hook is kept beside the guard as <door>.fab-user")
			return 2
		default:
			fmt.Fprintf(errw, "fab work install-guard: %s is not a word of this verb, REFUSED rather than dropped (%s)\n", w, installGuardUsage)
			return 2
		}
	}
	if profile != "" && ((profile != "leak" && profile != "rail") || !apply) {
		fmt.Fprintf(errw, "fab work install-guard: --profile takes leak, or rail (fleetd converts an existing rail hook chain, never births one), with --apply (%s)\n", installGuardUsage)
		return 2
	}
	if len(repos) == 0 && len(sweep) == 0 {
		cwd, err := os.Getwd()
		if err != nil {
			fmt.Fprintf(errw, "fab work install-guard: no working directory to read: %v\n", err)
			return 1
		}
		repos = []string{cwd}
	}
	fleetd, err := guardFleetd()
	if err != nil {
		fmt.Fprintf(errw, "fab work install-guard: UNKNOWN, nothing written: %v\n", err)
		return 1
	}
	named := []string{}
	for _, r := range repos {
		named = append(named, "--repo", r)
	}
	if len(sweep) > 0 {
		// The sweep's repositories as fleetd resolves them (the registry it reads), so each is read back below.
		var listed bytes.Buffer
		if code := guardInstallRun(append(append([]string{fleetd, "commit-guard", "install", "--list"}, sweep...), named...), &listed, errw); code != 0 {
			fmt.Fprintf(errw, "fab work install-guard: UNKNOWN, nothing written: the sweep's repositories did not read (fleetd exited %d)\n", code)
			return 1
		}
		repos = nil
		for _, line := range strings.Split(listed.String(), "\n") {
			if line = strings.TrimSpace(line); line != "" {
				repos = append(repos, line)
			}
		}
	}
	run := append(append([]string{fleetd, "commit-guard", "install"}, sweep...), named...)
	if apply {
		run = append(run, "--apply")
		if profile != "" {
			run = append(run, "--profile", profile)
		}
	}
	if downgrade {
		run = append(run, "--downgrade-push-tests")
	}
	code := guardInstallRun(run, out, errw)
	if code != 0 {
		fmt.Fprintf(errw, "fab work install-guard: the guard installer exited %d; each chain is read back below\n", code)
	}
	rc, armed := 0, "armed"
	// A profile the caller named and fleetd refused is a failed call, whatever the chain reads back: a rail kept armed by
	// its own guard after a refused --profile leak, or a rail conversion fleetd refused over a chain armed before it.
	if apply && profile != "" && code != 0 {
		fmt.Fprintf(errw, "fab work install-guard: the %s profile was REFUSED by the guard installer (exit %d); nothing it would have written is armed by this call\n", profile, code)
		rc, armed = 1, "still armed as before this call"
	}
	for _, repo := range repos {
		verdict := verifyGuardChain(repo)
		switch {
		case verdict.armed():
			fleetdOf, doors := "", []string{}
			for _, hook := range verdict.Hooks {
				doors = append(doors, hook.Door)
			}
			if len(verdict.Hooks) > 0 {
				fleetdOf = verdict.Hooks[0].Release
			}
			fmt.Fprintf(out, "fab work install-guard: %s: %s (%s, guard %s)\n", repo, armed, strings.Join(doors, ", "), fleetdOf)
		case apply:
			fmt.Fprintf(errw, "fab work install-guard: %s: %s after the install: %s\n", repo, strings.ToUpper(string(verdict.State)), verdict.Reason)
			rc = 1
		case verdict.State == guardUnknown:
			fmt.Fprintf(errw, "fab work install-guard: %s: UNKNOWN: %s\n", repo, verdict.Reason)
			rc = 1
		default:
			fmt.Fprintf(out, "fab work install-guard: %s: NOT ARMED: %s; dry run, nothing written: --apply arms it\n", repo, verdict.Reason)
		}
		switch verdict.NoteState {
		case guardArmed:
			fmt.Fprintf(out, "fab work install-guard: %s: advisory post-commit hook verified\n", repo)
		case guardNotArmed, guardUnknown:
			fmt.Fprintf(errw, "fab work install-guard: %s: advisory post-commit hook not verified: %s\n", repo, verdict.NoteReason)
		}
	}
	return rc
}
