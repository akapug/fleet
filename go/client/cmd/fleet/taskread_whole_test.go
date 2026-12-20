package main

import "testing"

func TestTaskWholeSkipsFilteredScanForWritesAndJSON(t *testing.T) {
	orig := taskFilterCheck
	t.Cleanup(func() { taskFilterCheck = orig })

	calls := 0
	filterResult := ""
	taskFilterCheck = func() string {
		calls++
		return filterResult
	}

	// Write verbs never page under read.budget_bytes and must not scan /proc.
	for _, verb := range []string{"add", "claim", "comment", "close", "observed", "update", "handoff", "report", "place", "standdown"} {
		if got := taskWhole(verb, []string{"task/1"}); got {
			t.Fatalf("taskWhole(%q) = true, want false", verb)
		}
	}
	if calls != 0 {
		t.Fatalf("write verbs invoked chatFiltered %d times, want 0", calls)
	}

	// Read verbs with --json before -- always print whole without scanning /proc.
	for _, verb := range []string{"show", "list", "priorities", "history"} {
		if got := taskWhole(verb, []string{"goal/12", "--json"}); !got {
			t.Fatalf("taskWhole(%q, --json) = false, want true", verb)
		}
	}
	if calls != 0 {
		t.Fatalf("--json reads invoked chatFiltered %d times, want 0", calls)
	}

	// Non-JSON read verbs and --json after -- still consult chatFiltered.
	filterResult = ""
	if got := taskWhole("show", []string{"goal/12"}); got {
		t.Fatalf("unfiltered non-JSON show returned true, want false")
	}
	if calls != 1 {
		t.Fatalf("non-JSON show calls = %d, want 1", calls)
	}

	filterResult = "its output is piped to another program (pid 42), which may not show every row"
	if got := taskWhole("show", []string{"goal/12", "--", "--json"}); !got {
		t.Fatalf("filtered show with --json after -- returned false, want true")
	}
	if calls != 2 {
		t.Fatalf("show with --json after -- calls = %d, want 2", calls)
	}
}
