package main

import (
	"strings"
	"testing"
)

func TestAFlakeIsPostedOnlyToARoomWithAStableDeliveryID(t *testing.T) {
	var posts [][2]string
	saved := flakePoster
	defer func() { flakePoster = saved }()
	flakePoster = func(room, text string) ([]byte, error) {
		posts = append(posts, [2]string{room, text})
		return nil, nil
	}
	job := map[string]any{"tip": "abc", "job_id": "job_1"}
	postFlakes(job, map[string]any{"flake_room": "rebuild", "first_flakes": []any{"t (m.C.t)"}, "said": "flaky"})
	postFlakes(job, map[string]any{"flake_room": "rebuild", "first_flakes": []any{}, "said": "seen before"})
	postFlakes(job, map[string]any{"flake_room": nil, "first_flakes": []any{"t (m.C.t)"}})
	postFlakes(job, map[string]any{"flake_room": "no room; rm", "first_flakes": []any{"t (m.C.t)"}})
	if len(posts) != 1 || posts[0][0] != "rebuild" {
		t.Fatalf("posts = %v", posts)
	}
	// At-least-once: a replay of the same answer posts again, and both posts carry the same delivery id to fold by.
	postFlakes(job, map[string]any{"flake_room": "rebuild", "first_flakes": []any{"t (m.C.t)"}, "said": "flaky"})
	want := "delivery: land-flake:job_1:t (m.C.t)"
	if len(posts) != 2 || !strings.Contains(posts[0][1], want) || !strings.Contains(posts[1][1], want) {
		t.Fatalf("posts = %v, want each to carry %q", posts, want)
	}
}
