package main

import (
	"encoding/base64"
	"fmt"
	"strconv"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

// fab log -n N past one frame reads the log backwards in pages and prints the same lines.
func TestLogLinesPastOneFrameArePagedBackwards(t *testing.T) {
	text, cases := bigLogCases()
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.get" {
			return map[string]any{"ok": true, "job": fabdtest.Job("FAILED", map[string]any{"exit_code": 1})}
		}
		return bigLog(text, fields)
	})
	for n, want := range cases {
		code, out, errout := captureLogCommand(t, "log", "job-big", "-n", strconv.Itoa(n))
		if code != 0 || out != want || !strings.Contains(errout, "finished, exit 1") {
			t.Errorf("-n %d: exit=%d, %d bytes, want %d; stderr %.300q", n, code, len(out), len(want), errout)
		}
	}
	if !strings.Contains(logHelpText, "--offset 0 | grep -n PATTERN") {
		t.Errorf("the help names no way to search a whole log: %q", logHelpText)
	}
}

// bigLog answers job.log as fabd does: a page of at most 1 MiB, and a `lines` reply past the 16 MiB frame refused.
func bigLog(text string, fields map[string]any) map[string]any {
	if n, ok := fields["lines"].(float64); ok {
		start := len(text)
		if n > 0 {
			start = 0
			for i, seen := len(text)-2, 0; i >= 0; i-- {
				if text[i] == '\n' {
					if seen++; seen == int(n) {
						start = i + 1
						break
					}
				}
			}
		}
		if (len(text)-start)*4/3 > 16<<20 {
			return map[string]any{"ok": false, "error": "TOO_LARGE", "detail": "past the 16777216-byte frame"}
		}
		return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte(text[start:])), "next": len(text), "total": len(text), "eof": true}
	}
	offset := min(int(fields["offset"].(float64)), len(text))
	end := min(offset+min(int(fields["limit"].(float64)), 1<<20), len(text))
	return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte(text[offset:end])), "next": end, "total": len(text), "eof": end == len(text)}
}

// bigLogCases: a log above one frame, and what -n prints of it.
func bigLogCases() (string, map[int]string) {
	var log strings.Builder
	for i := 0; i < 130_000; i++ {
		fmt.Fprintf(&log, "%06d %s\n", i, strings.Repeat("x", 120+i%17))
	}
	text := log.String()
	from := func(line int) string { return text[strings.Index(text, fmt.Sprintf("%06d x", line)):] }
	return text, map[int]string{0: "", 3: from(129_997), 120_000: from(10_000), 129_999: from(1), 130_000: text, 200_000: text}
}
