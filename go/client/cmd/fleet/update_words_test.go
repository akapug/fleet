package main

import (
	"os"
	"os/exec"
	"strings"
	"testing"
)

// "fleet upgrade" and "fleet update" are what a person types first: they were "unknown command (typo or unavailable)".
func TestUpdateIsAnsweredWithTheCommandThatDoesIt(t *testing.T) {
	if words := os.Getenv("UPDATE_WORDS"); words != "" {
		f := strings.Fields(words)
		diagnose(&routeTable{Routes: map[string]string{"fleet seat list": "new", "fab test": "new"}}, t.TempDir(), f[0], f[1:])
		return
	}
	for _, words := range []string{"fleet upgrade", "fleet update", "fab upgrade", "fleet update v0.1.2"} {
		cmd := exec.Command(os.Args[0], "-test.run=^TestUpdateIsAnsweredWithTheCommandThatDoesIt$")
		cmd.Env = append(os.Environ(), "UPDATE_WORDS="+words)
		out, err := cmd.CombinedOutput()
		if cmd.ProcessState.ExitCode() != 3 || !strings.Contains(string(out), "run `fleet-upgrade`") || strings.Contains(string(out), "typo") {
			t.Errorf("%s: %v\n%s", words, err, out)
		}
	}
	for _, product := range []string{"fleet", "fab"} {
		if page := productHelp(&routeTable{Routes: map[string]string{}}, t.TempDir(), product); !strings.Contains(page, "To update Fleet and Fab: fleet-upgrade") {
			t.Errorf("%s --help does not say how to update:\n%s", product, page)
		}
	}
}

func TestTheOtherProductsCommandNamedIsOneItLists(t *testing.T) {
	if words := os.Getenv("OTHER_WORDS"); words != "" {
		f := strings.Fields(words)
		diagnose(&routeTable{Routes: map[string]string{"fab release": "new", "fab release nightly run": "new", "fab test": "new"}}, t.TempDir(), f[0], f[1:])
		return
	}
	for words, want := range map[string]string{
		"fleet release status":      "type `fab release --help`",
		"fleet release nightly run": "type `fab release nightly run`",
		"fleet test one_name":       "type `fab test one_name`",
	} {
		cmd := exec.Command(os.Args[0], "-test.run=^TestTheOtherProductsCommandNamedIsOneItLists$")
		cmd.Env = append(os.Environ(), "OTHER_WORDS="+words)
		if out, _ := cmd.CombinedOutput(); !strings.Contains(string(out), want) {
			t.Errorf("%s: want %s in %s", words, want, out)
		}
	}
}

// init-local said "nothing changed" while Fab ran on from the release before the update.
func TestInitLocalNamesAFabdFromAnotherRelease(t *testing.T) {
	was := initLocalProcesses
	defer func() { initLocalProcesses = was }()
	initLocalProcesses = func() string {
		return "    1 /sbin/init\n 2893 /h/runtime/releases/0ld/bin/fabd --state-root /h/.fab/fabd serve\n   77 /h/runtime/releases/0ld/bin/fabd --state-root /other serve\n"
	}
	if pid, runs := olderFabd("/h/.fab/fabd", "/h/runtime/releases/new"); pid != "2893" || runs != "0ld" {
		t.Errorf("another release's fabd: pid %q of %q", pid, runs)
	}
	if pid, _ := olderFabd("/h/.fab/fabd", "/h/runtime/releases/0ld"); pid != "" {
		t.Errorf("our own release's fabd is told as older: %s", pid)
	}
	if pid, _ := olderFabd("/none", "/h/runtime/releases/new"); pid != "" {
		t.Errorf("another state root's fabd: %s", pid)
	}
}

func TestUpdateHelpNamesFleetUpgradeOnlyWhereItStands(t *testing.T) {
	was := updateWordsOnPath
	defer func() { updateWordsOnPath = was }()
	updateWordsOnPath = func(string) bool { return false }
	page := productHelp(&routeTable{Routes: map[string]string{}}, t.TempDir(), "fleet")
	if strings.Contains(page, "fleet-upgrade --help") {
		t.Errorf("help names a program the PATH does not carry:\n%s", page)
	}
	if !strings.Contains(page, "release follower") || !strings.Contains(page, "not on this machine") {
		t.Errorf("help does not say how this machine is updated:\n%s", page)
	}
	updateWordsOnPath = func(string) bool { return true }
	page = productHelp(&routeTable{Routes: map[string]string{}}, t.TempDir(), "fleet")
	if !strings.Contains(page, "To update Fleet and Fab: fleet-upgrade (fleet-upgrade --help)") {
		t.Errorf("help with fleet-upgrade on the PATH does not name it:\n%s", page)
	}
	if strings.Contains(page, "release follower") {
		t.Errorf("help names the follower beside the command that stands:\n%s", page)
	}
}

func TestAJobVerbTypedWithoutJobIsNamedWhole(t *testing.T) {
	if words := os.Getenv("JOB_WORDS"); words != "" {
		f := strings.Fields(words)
		diagnose(&routeTable{Routes: map[string]string{"fab job": "new", "fab test": "new", "fleet seat list": "new"}}, t.TempDir(), f[0], f[1:])
		return
	}
	for words, want := range map[string]string{
		"fab cancel job_0a1b":        "type `fab job cancel job_0a1b`",
		"fab state job_0a1b":         "type `fab job state job_0a1b`",
		"fab artifacts job_0a1b":     "type `fab job artifacts job_0a1b`",
		"fab cancel --help":          "type `fab job --help`",
		"fab submit --help":          "type `fab test --help`",
		"fab submit -- cargo build":  "type `fab test -- cargo build`",
		"fab nosuchverbatall --help": "unknown command \"nosuchverbatall\"",
		"fleet cancel job_0a1b":      "type `fab job cancel job_0a1b`",
	} {
		cmd := exec.Command(os.Args[0], "-test.run=^TestAJobVerbTypedWithoutJobIsNamedWhole$")
		cmd.Env = append(os.Environ(), "JOB_WORDS="+words)
		out, _ := cmd.CombinedOutput()
		if cmd.ProcessState.ExitCode() != 3 || !strings.Contains(string(out), want) || !strings.Contains(string(out), "Nothing changed") {
			t.Errorf("%s: want %s in %s", words, want, out)
		}
	}
}

func TestAConfigSpellingNamesASettingCallThatExists(t *testing.T) {
	if words := os.Getenv("CONFIG_WORDS"); words != "" {
		f := strings.Fields(words)
		diagnose(&routeTable{Routes: map[string]string{"fleet settings": "new", "fleet chat read": "new", "fab test": "new"}}, t.TempDir(), f[0], f[1:])
		return
	}
	for words, want := range map[string]string{
		"fleet config show inject.prompt_budget": "fleet settings get inject.prompt_budget",
		"fleet config get inject.prompt_budget":  "fleet settings get inject.prompt_budget",
		"fleet config read inject.prompt_budget": "fleet settings get inject.prompt_budget",
		// The key is the word after the verb, never the last one: a flag or a value after it is not the key.
		"fleet config get inject.prompt_budget --json": "fleet settings get inject.prompt_budget",
		// A flag right after the verb is not the key either: the key is the first word that is not one.
		"fleet config get --json inject.prompt_budget": "fleet settings get inject.prompt_budget",
		// With no key at all, the answer names KEY, never a flag and never nothing.
		"fleet config get --json": "fleet settings get KEY",
		// `set` is a write, so it is told the write that exists, never the read.
		"fleet config set inject.prompt_budget 5000": "fleet settings set KEY VALUE --because TEXT",
	} {
		cmd := exec.Command(os.Args[0], "-test.run=^TestAConfigSpellingNamesASettingCallThatExists$")
		cmd.Env = append(os.Environ(), "CONFIG_WORDS="+words)
		out, _ := cmd.CombinedOutput()
		if cmd.ProcessState.ExitCode() != 3 || !strings.Contains(string(out), want) || !strings.Contains(string(out), "Nothing changed") {
			t.Errorf("%s: want %s in %s", words, want, out)
		}
		// The answer never names a verb the two products do not have.
		if strings.Contains(string(out), "fab config show") || strings.Contains(string(out), "fleet config show") {
			t.Errorf("%s: named a verb that does not exist: %s", words, out)
		}
		// A flag is never named as a setting key.
		if strings.Contains(string(out), "settings get --") || strings.Contains(string(out), "settings set --") {
			t.Errorf("%s: named a flag as a key: %s", words, out)
		}
		// A read is never answered with the write, and a write never with the read.
		if strings.HasPrefix(want, "fleet settings get") && strings.Contains(string(out), "fleet settings set") {
			t.Errorf("%s: a read was answered with the write: %s", words, out)
		}
	}
}
