package fabclient

import (
	"encoding/base64"
	"fmt"
	"net"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

// fab log -n N past one frame reads the log backwards in pages and prints the same lines.
func TestTailLinesPastOneFrameArePagedBackwards(t *testing.T) {
	text, cases := bigLogCases()
	root := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, root, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] == "job.get" {
			return map[string]any{"ok": true, "job": map[string]any{"job_id": "job_big", "state": "FAILED", "terminal": true, "exit_code": 1}}, true
		}
		return bigLog(text, req), true
	})
	for n, want := range cases {
		code, out, errout := captureRun([]string{"tail", "--client-root", root, "-n", strconv.Itoa(n), "job_big"})
		if code != 0 || out != want {
			t.Errorf("-n %d: exit=%d, %d bytes, want %d; stderr %.300q", n, code, len(out), len(want), errout)
		}
	}
	if _, help, _ := captureRun([]string{"tail", "--help"}); !strings.Contains(help, "--offset 0 | grep -n PATTERN") {
		t.Errorf("the help names no way to search a whole log: %q", help)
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
