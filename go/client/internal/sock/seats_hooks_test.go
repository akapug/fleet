package sock

import (
	"os"
	"path/filepath"
	"testing"
)

func TestReadyPredicateDoesNotRecordDown(t *testing.T) {
	state, path := servedRoot(t)
	phaseRecord(t, state, phaseReady, 0)
	if startWindow(path) {
		t.Fatal("ready front is not starting")
	}
	if _, err := os.Stat(filepath.Join(state, DialDownFile)); !os.IsNotExist(err) {
		t.Fatalf("predicate wrote down marker: %v", err)
	}
}
