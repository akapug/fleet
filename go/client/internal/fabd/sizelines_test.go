package fabd

import (
	"reflect"
	"testing"
)

// SizeLines names the kinds it left out as unmetered (fabd/kinduse.py Book.left_out), as fabd/client.py's size_lines does.
func TestSizeLinesNamesUnmeteredKindsLeftOut(t *testing.T) {
	if got := SizeLines(map[string]any{"sizes": []any{}}); got != nil {
		t.Fatalf("no rows and none left out prints nothing, as before: %q", got)
	}
	reply := map[string]any{"sizes": []any{}, "sizes_unmetered": map[string]any{
		"kinds": 1.0, "runs": 3.0, "why": []any{"why text"}}}
	want := []string{
		"SIZES (job kinds asking past fab.learn_factor times their use; fab.learn_clamp sizes them by it)",
		"  1 kinds (3 runs) left out: unmetered (why text); sized by use again after fab.learn_samples covered runs in a row",
	}
	if got := SizeLines(reply); !reflect.DeepEqual(got, want) {
		t.Fatalf("got %q want %q", got, want)
	}
}
