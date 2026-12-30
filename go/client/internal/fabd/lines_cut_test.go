package fabd

import "testing"

func TestCutSentenceBulkJob(t *testing.T) {
	rec := map[string]any{"job_id": "job_bulk", "land_priority": false, "kind": "TEST"}
	said := CutSentence("job_bulk", rec)
	if !contains(said, "runs on for about 10 more minutes and is then stopped") {
		t.Errorf("bulk job: want the 10-minute sentence, got: %s", said)
	}
	if !contains(said, "fab job wait job_bulk keeps it") {
		t.Errorf("bulk job: want 'fab job wait ... keeps it', got: %s", said)
	}
}

func TestCutSentenceKeptKindLand(t *testing.T) {
	rec := map[string]any{"job_id": "job_land", "land_priority": true, "kind": "TEST"}
	said := CutSentence("job_land", rec)
	if !contains(said, "the job goes on if this command is cut or moved to the background") {
		t.Errorf("land job: want the kept-kind sentence, got: %s", said)
	}
	if !contains(said, "fab job wait job_land follows it") {
		t.Errorf("land job: want 'fab job wait ... follows it', got: %s", said)
	}
}

func TestCutSentenceKeptKindKeeper(t *testing.T) {
	rec := map[string]any{"job_id": "job_keeper", "idempotency_key": "keeper-check-1"}
	said := CutSentence("job_keeper", rec)
	if !contains(said, "the job goes on if this command is cut or moved to the background") {
		t.Errorf("keeper job: want the kept-kind sentence, got: %s", said)
	}
}

func TestCutSentenceUnknownKind(t *testing.T) {
	// nil record: the careful sentence (the current one).
	said := CutSentence("job_unknown", nil)
	if !contains(said, "the job goes on if this command is cut or moved to the background") {
		t.Errorf("unknown kind: want the careful sentence, got: %s", said)
	}
	// Empty record with no class signal: also the careful sentence.
	rec := map[string]any{"job_id": "job_empty"}
	said2 := CutSentence("job_empty", rec)
	if !contains(said2, "the job goes on if this command is cut or moved to the background") {
		t.Errorf("empty record: want the careful sentence, got: %s", said2)
	}
}

func contains(s, sub string) bool {
	return len(s) >= len(sub) && (s == sub || len(sub) == 0 ||
		func() bool {
			for i := 0; i+len(sub) <= len(s); i++ {
				if s[i:i+len(sub)] == sub {
					return true
				}
			}
			return false
		}())
}
