package main

import (
	"testing"
)

func submittedBooking(t *testing.T, extraArgs []string, envBooking string) (string, bool) {
	t.Helper()
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_book_attr", project: "proj_book"}
	s := setupEnv(t, c.handle)
	t.Setenv("FAB_BOOKING", envBooking)
	args := append([]string{"test", "--repo", repo, "--quiet", "--detach"}, extraArgs...)
	args = append(args, "--", "true")
	if code := run(args); code != 0 {
		t.Fatalf("fab test %v (FAB_BOOKING=%q) exited %d, want 0", extraArgs, envBooking, code)
	}
	for _, request := range s.Seen() {
		if request.Op == "job.submit" {
			raw, ok := request.Fields["booking"]
			if !ok {
				return "", false
			}
			got, _ := raw.(string)
			return got, true
		}
	}
	t.Fatal("no native job.submit observed")
	return "", false
}

func TestBookingFlagReachesJobSubmit(t *testing.T) {
	got, ok := submittedBooking(t, []string{"--booking", "b1700-abc123"}, "")
	if !ok || got != "b1700-abc123" {
		t.Fatalf("job.submit booking=(%q, ok=%v), want (%q, true)", got, ok, "b1700-abc123")
	}
}

func TestBookingEnvReachesJobSubmit(t *testing.T) {
	got, ok := submittedBooking(t, nil, "b1700-env456")
	if !ok || got != "b1700-env456" {
		t.Fatalf("job.submit booking=(%q, ok=%v), want (%q, true)", got, ok, "b1700-env456")
	}
}

func TestBookingFlagOverridesEnv(t *testing.T) {
	got, ok := submittedBooking(t, []string{"--booking", "b1700-flag78"}, "b1700-env456")
	if !ok || got != "b1700-flag78" {
		t.Fatalf("job.submit booking=(%q, ok=%v), want (%q, true)", got, ok, "b1700-flag78")
	}
}

func TestNoBookingFlagOrEnvSendsNoBookingField(t *testing.T) {
	if got, ok := submittedBooking(t, nil, ""); ok {
		t.Fatalf("absent --booking and empty FAB_BOOKING still sent booking=%q", got)
	}
}
