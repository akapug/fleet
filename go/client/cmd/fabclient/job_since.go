package fabclient

import (
	"errors"
	"fmt"
	"reflect"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

// sinceAge reads --since: 24h, 90m, 7d, 14d.
func sinceAge(word string) (time.Duration, error) {
	if days, ok := strings.CutSuffix(word, "d"); ok {
		if n, err := strconv.Atoi(days); err == nil && n > 0 && n <= 36500 {
			return time.Duration(n) * 24 * time.Hour, nil
		}
	} else if age, err := time.ParseDuration(word); err == nil && age >= time.Second {
		return age, nil
	}
	return 0, errors.New("fab: --since takes how far back to read: 24h, 7d, 14d")
}

func listSince(b *fabd.Binding, o fabd.JobListOptions, age time.Duration) (map[string]any, error) {
	since := time.Now().Add(-age).Unix()
	fields := map[string]any{"project": o.Project, "since": since}
	for key, word := range map[string]string{"state": o.State, "tree": o.Tree, "lane": o.Lane, "seat": o.Seat} {
		if word != "" {
			fields[key] = word
		}
	}
	jobs, seen := []any{}, map[string]bool{}
	var until int64
	var after any
	for {
		if o.Limit > 0 {
			fields["limit"] = o.Limit - len(jobs)
		}
		reply, err := fabd.CallRetrying(b, proto.Request{Op: "job.list", Fields: fields}, "")
		if err != nil {
			return nil, fmt.Errorf("fab job list: stopped after %d finished jobs, nothing listed: %w", len(jobs), err)
		}
		// A fabd that predates since answers its memory's list: never passed off as the window.
		if got, ok := fabd.NumIntOK(reply["since"]); !ok || got != since {
			return nil, errors.New("fab job list: this fabd does not read --since (it predates it); nothing listed")
		}
		if n, ok := fabd.NumIntOK(reply["until"]); ok && until == 0 {
			until = n
		}
		page, _ := reply["jobs"].([]any)
		for _, row := range page {
			// Once each: a result removed by retention during the walk moves its job to an older stamp.
			m, _ := row.(map[string]any)
			if id := fabd.Str(m["job_id"]); !seen[id] {
				seen[id] = true
				jobs = append(jobs, row)
			}
		}
		next, _ := reply["next_after"].([]any)
		window := fmt.Sprintf("fab job list: finished jobs from %s to %s: %d listed", dayClockZ(since), dayClockZ(until), len(jobs))
		answer := map[string]any{"jobs": jobs, "since": since, "until": until, "whole": next == nil}
		if next == nil {
			answer["said"] = window + ", whole"
			return answer, nil
		}
		if o.Limit > 0 && len(jobs) >= o.Limit {
			back, _ := fabd.NumIntOK(next[0])
			answer["said"] = fmt.Sprintf("%s, NOT whole: cut at --limit %d, read back to %s", window, o.Limit, dayClockZ(back))
			return answer, nil
		}
		if reflect.DeepEqual(after, any(next)) {
			return nil, fmt.Errorf("fab job list: fabd answered the same next_after twice after %d jobs; nothing listed", len(jobs))
		}
		after, fields["after"] = next, next
	}
}
