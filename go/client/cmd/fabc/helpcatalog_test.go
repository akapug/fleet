package main

import (
	"slices"
	"testing"
)

func TestHelpSubjectsUseGrammarNotProse(t *testing.T) {
	page := "usage: fab job get|wait|log ID\n  fab job cancel ID\nSee fab job invented in this example.\n"
	want := []string{"job", "job cancel", "job get", "job log", "job wait"}
	if got := helpSubjects("job", page); !slices.Equal(got, want) {
		t.Fatalf("grammar subjects=%q want=%q", got, want)
	}
}

func TestParserHelpPagesKeepNativeReadScope(t *testing.T) {
	pages := parserHelpPages()
	for _, leaf := range []string{"show", "list", "priorities", "handoff", "add", "comment", "close", "observed", "update", "report", "place"} {
		command := "fab task " + leaf
		if got := pages[command]; got != readUsage("task")+"\n" {
			t.Errorf("%s lost its native read usage: %q", command, got)
		}
	}
	for _, leaf := range []string{"list", "claim", "release", "stash", "gc"} {
		command := "fab work " + leaf
		if got := pages[command]; got != readUsage("work")+"\n" {
			t.Errorf("%s lost its native read usage: %q", command, got)
		}
	}
	for _, command := range []string{"fab task assign", "fab task mirror", "fab work clone"} {
		if _, ok := pages[command]; ok {
			t.Errorf("read cache claimed another owner's spelling: %s", command)
		}
	}
}
