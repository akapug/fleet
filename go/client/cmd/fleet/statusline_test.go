package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The shape Claude Code 2.1.358 passes a statusLine command.
const statusRecorded = `{"session_id":"s-1","cwd":"/home/x/dev","workspace":{"current_dir":"/home/x/dev/private-name"},
"model":{"id":"claude-opus-5-6","display_name":"Opus"},"transcript_path":"/home/x/secret.jsonl",
"rate_limits":{"five_hour":{"used_percentage":34,"resets_at":20000},"seven_day":{"used_percentage":39,"resets_at":500000}},
"cost":{"total_cost_usd":1.25,"total_api_duration_ms":900},"context_window":{"used_percentage":12},
"prompt_cache":{"hit_ratio":0.93,"misses":2,"last_miss_cause":{"causes":["ttl"]}}}`

func statusEnv(k string) string {
	return map[string]string{"HOME": "/home/x", "FLEET_CHAT_NAME": "seat-a"}[k]
}

func statusKept(t *testing.T, dir string) statusReading {
	t.Helper()
	b, err := os.ReadFile(filepath.Join(dir, "seat-a.json"))
	if err != nil {
		t.Fatal(err)
	}
	var r statusReading
	if err := json.Unmarshal(b, &r); err != nil {
		t.Fatal(err)
	}
	return r
}

func TestStatuslineKeepsTheRecordedReading(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "statusline")
	line := statusLine(dir, "", []byte(statusRecorded), statusEnv, 10000)
	if !strings.HasPrefix(line, "opus-5-6 | ~/dev/private-name · 5h 34%, renews ") || !strings.HasSuffix(line, " · week 39%") {
		t.Fatalf("line: %q", line)
	}
	r := statusKept(t, dir)
	if r.At != 10000 || r.FiveHour.Used != 34 || r.SevenDay.ResetAt != 500000 || string(r.CostUSD) != "1.25" || r.Proxied {
		t.Fatalf("record: %+v", r)
	}
	b, _ := os.ReadFile(filepath.Join(dir, "seat-a.json"))
	for _, private := range []string{"private-name", "secret", "transcript"} {
		if strings.Contains(string(b), private) {
			t.Fatalf("the record keeps %q: %s", private, b)
		}
	}
	// A redraw with no new answer keeps the age and adds no history line inside the minute.
	statusLine(dir, "", []byte(statusRecorded), statusEnv, 10030)
	if r := statusKept(t, dir); r.At != 10000 {
		t.Fatalf("a redraw renewed the reading: %v", r.At)
	}
	// Ten minutes on, one answer and 10 points later: the pace and when it runs dry.
	later := strings.Replace(strings.Replace(statusRecorded, `:34,`, `:44,`, 1), `:900`, `:1900`, 1)
	line = statusLine(dir, "", []byte(later), statusEnv, 10600)
	if !strings.Contains(line, "5h 44%, 60%/h, full ") {
		t.Fatalf("pace: %q", line)
	}
	h, _ := os.ReadFile(filepath.Join(dir, "seat-a.jsonl"))
	if n := strings.Count(string(h), "\n"); n != 2 {
		t.Fatalf("history lines: %d\n%s", n, h)
	}
}

func TestStatuslineWithoutRateLimits(t *testing.T) {
	dir := t.TempDir()
	in := `{"session_id":"s-2","cwd":"/srv","model":{"id":"qwen3"},"cost":{"total_cost_usd":0.1}}`
	line := statusLine(dir, "", []byte(in), statusEnv, 10000)
	if line != "qwen3 | /srv" {
		t.Fatalf("line: %q", line)
	}
	if r := statusKept(t, dir); r.FiveHour != nil || r.SevenDay != nil {
		t.Fatalf("a window nobody gave: %+v", r)
	}
	if got := statusLine(dir, "", []byte("not json"), statusEnv, 1); got != "" {
		t.Fatalf("garbage printed %q", got)
	}
}

// A local model's window: the gate's measured numbers, a fresh memo's helpers, the context.
func TestStatuslineOfALocalModel(t *testing.T) {
	answer := `{"v":1,"seat":"s","window_s":60,"tok_s":412.5,"cards":[{"card":"c0","tok_s":180.2,"tok_s_all_seats":598.4,"open":6},
{"card":"c1","tok_s":232.3,"tok_s_all_seats":232.3}],"agents":[{"id":"a1","kind":"helper","tok_s_writing":27},{"id":"main","kind":"main","tok_s":21.4,"tok_s_writing":61.6}]}`
	gate := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.RequestURI() != "/engine?for=speed" {
			http.NotFound(w, r)
			return
		}
		fmt.Fprint(w, answer)
	}))
	defer gate.Close()
	env := func(k string) string {
		return map[string]string{"FLEET_CHAT_NAME": "seat-a", "ANTHROPIC_BASE_URL": gate.URL}[k]
	}
	memos := t.TempDir()
	memo := filepath.Join(memos, "stopguard-slots-seat-a.json")
	if err := os.WriteFile(memo, []byte(`{"at":9990,"working":31,"effective":35}`), 0o600); err != nil {
		t.Fatal(err)
	}
	in := []byte(`{"session_id":"s-3","model":{"id":"qwen4-35b-a3b"},"context_window":{"used_percentage":48}}`)
	want := "Qwen · 62 tok/s here · 831 tok/s both cards · 31 of 35 helpers · context 48%"
	if line := statusLine("", memos, in, env, 10000); line != want {
		t.Fatalf("line: %q", line)
	}
	// An old memo and a gate that no longer answers print nothing of their own.
	gate.Close()
	if line := statusLine("", memos, in, env, 10051); line != "Qwen · context 48%" {
		t.Fatalf("an old reading was shown: %q", line)
	}
	if statusLoopback("https://api.example.com") != "" || statusLoopback("http://10.0.0.1:8") != "" {
		t.Fatal("a door off this host would be asked")
	}
}
