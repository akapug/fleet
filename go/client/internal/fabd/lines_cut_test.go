package fabd

import "testing"

func TestCutSentenceBulkJob(t *testing.T) {
	rec := map[string]any{"job_id": "job_bulk", "land_priority": false, "kind": "TEST"}
	said := CutSentence("job_bulk", rec, false)
	if !contains(said, "runs on for about 10 more minutes and is then stopped") {
		t.Errorf("bulk job: want the 10-minute sentence, got: %s", said)
	}
	if !contains(said, "fab job wait job_bulk keeps it") {
		t.Errorf("bulk job: want 'fab job wait ... keeps it', got: %s", said)
	}
}

func TestCutSentenceKeptKindLand(t *testing.T) {
	rec := map[string]any{"job_id": "job_land", "land_priority": true, "kind": "TEST"}
	said := CutSentence("job_land", rec, false)
	if !contains(said, "the job goes on if this command is cut or moved to the background") {
		t.Errorf("land job: want the kept-kind sentence, got: %s", said)
	}
	if !contains(said, "fab job wait job_land follows it") {
		t.Errorf("land job: want 'fab job wait ... follows it', got: %s", said)
	}
}

func TestCutSentenceKeptKindKeeper(t *testing.T) {
	rec := map[string]any{"job_id": "job_keeper", "idempotency_key": "keeper-check-1"}
	said := CutSentence("job_keeper", rec, false)
	if !contains(said, "the job goes on if this command is cut or moved to the background") {
		t.Errorf("keeper job: want the kept-kind sentence, got: %s", said)
	}
}

func TestCutSentenceDetachSaysWhatEndsIt(t *testing.T) {
	rec := map[string]any{"job_id": "job_det", "land_priority": false, "kind": "TEST"}
	said := CutSentence("job_det", rec, true)
	if !contains(said, "nobody ends it for a lost client") {
		t.Errorf("detached job: want the no-keep sentence, got: %s", said)
	}
	if !contains(said, "the 10-minute grace does not apply") {
		t.Errorf("detached job: want the grace named as not applying, got: %s", said)
	}
	if !contains(said, "it ends at its own wall") {
		t.Errorf("detached job: want its own wall named, got: %s", said)
	}
	if contains(said, "runs on for about 10 more minutes and is then stopped") {
		t.Errorf("detached job: the 10-minute sentence is false for it, got: %s", said)
	}
	// The wall is not one number: engine.rs gives a day only when the submit carried keep_on_loss, which --cancel-on-exit
	// withholds, so a length named here would be wrong for that input. The sentence names the wall and no length of it.
	if contains(said, "a day") {
		t.Errorf("detached job: named a wall length that is wrong for --cancel-on-exit, got: %s", said)
	}
	if !contains(said, "`fab job wait job_det` follows it") {
		t.Errorf("detached job: want the wait named, got: %s", said)
	}
	// The attached base is false here: this client is not following, so nothing prints "here whole".
	if contains(said, "prints here whole") {
		t.Errorf("detached job: opened with the attached sentence, got: %s", said)
	}
	if !contains(said, "this client is not following it") {
		t.Errorf("detached job: want the no-follower fact named, got: %s", said)
	}
	// A kept kind asked for with --detach gets the same honest line: with no client attached, nothing ends it either way.
	land := map[string]any{"job_id": "job_det_land", "land_priority": true}
	if !contains(CutSentence("job_det_land", land, true), "nobody ends it for a lost client") {
		t.Errorf("detached kept kind: want the no-keep sentence too, got: %s", CutSentence("job_det_land", land, true))
	}
	// And the same job attached keeps the class sentence: the 10-minute grace is true for it.
	if !contains(CutSentence("job_det_land", land, false), "the job goes on if this command is cut or moved to the background") {
		t.Errorf("attached kept kind: want the kept-kind sentence, got: %s", CutSentence("job_det_land", land, false))
	}
}

func TestCutSentenceUnknownKind(t *testing.T) {
	// nil record: the careful sentence (the current one).
	said := CutSentence("job_unknown", nil, false)
	if !contains(said, "the job goes on if this command is cut or moved to the background") {
		t.Errorf("unknown kind: want the careful sentence, got: %s", said)
	}
	// Empty record with no class signal: also the careful sentence.
	rec := map[string]any{"job_id": "job_empty"}
	said2 := CutSentence("job_empty", rec, false)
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
