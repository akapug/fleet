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

// Only what an answer added counts against a week, from the percent the first such answer showed; another session's
// cost is never taken for this one's rise.
func TestStatuslineCountsAWeeksDollars(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "statusline")
	for _, step := range []struct{ session, used, usd string }{
		{"s-1", "39", "1.25"}, {"s-1", "40", "3.25"}, {"s-1", "40", "3.25"}, {"s-1", "46", "13.25"}, {"s-2", "47", "500"}, {"s-2", "48", "501"},
	} {
		statusLine(dir, "", []byte(strings.NewReplacer(`"s-1"`, `"`+step.session+`"`, `:39,`, ":"+step.used+",", `:1.25,`, ":"+step.usd+",").Replace(statusRecorded)), statusEnv, 10000)
	}
	if w := statusKept(t, dir).Weeks; len(w) != 1 || w[0] != (statusCounted{ResetAt: 500000, USD: 11, From: 40, To: 48}) {
		t.Fatalf("weeks: %+v", w)
	}
}

func TestStatuslineKeepsTheRecordedReading(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "statusline")
	// The whole pool's helpers, not the agent's own.
	memos := t.TempDir()
	pools := `{"at":9800,"seats":{"seat-a":"claude@g"},"pools":{"claude@g":{"working":28,"of":48}},"work":{"seat-a":{"open":6,"landed":20,"out":2}}}`
	if err := os.WriteFile(filepath.Join(memos, "pool-helpers.json"), []byte(pools), 0o600); err != nil {
		t.Fatal(err)
	}
	// The pool forecast fleet keeps lands the account that renews when this window does.
	forecast := `{"fresh_until":20000,"families":{"anthropic":{"reset_walk":{"accounts":[{"label":"a","reset_at":500000,"strand_pct":8}]}}},"codex":{}}`
	if err := os.WriteFile(filepath.Join(memos, "even-pace.json"), []byte(forecast), 0o600); err != nil {
		t.Fatal(err)
	}
	// Before its first answer a Claude window gives no plan window: the pool's current account is not said to be its own.
	other := `{"fresh_until":20000,"families":{"anthropic":{"account_details":[{"label":"b","current":true,"meters":[{"primary":true,"used_pct":30,"reset_at":500000}]}]}}}`
	if err := os.WriteFile(filepath.Join(memos, "even-pace.json"), []byte(other), 0o600); err != nil {
		t.Fatal(err)
	}
	if line := statusLine("", memos, []byte(`{"model":{"id":"claude-opus-5-6"}}`), statusEnv, 10000); strings.Contains(line, "week") {
		t.Fatalf("another account's week: %q", line)
	}
	if err := os.WriteFile(filepath.Join(memos, "even-pace.json"), []byte(forecast), 0o600); err != nil {
		t.Fatal(err)
	}
	line := statusLine(dir, memos, []byte(statusRecorded), statusEnv, 10000)
	if !strings.HasPrefix(line, "\x1b[90mOpus 5.6 · claude 28 of 48 helpers · week 39%, on pace for 92% by ") || !strings.HasSuffix(line, "\n\x1b[90mcontext 12% · cache 93% · $1 at API prices · 6 open tasks · \x1b[33m20 landed today, 2 taken out\x1b[90m\x1b[0m") || !strings.Contains(line, " · 5h 34%, renews ") {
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
	if line != "\x1b[90mQwen\x1b[0m" {
		t.Fatalf("line: %q", line)
	}
	if r := statusKept(t, dir); r.FiveHour != nil || r.SevenDay != nil {
		t.Fatalf("a window nobody gave: %+v", r)
	}
	// GLM's pool is its seller's on the board; a pool with no place says nothing of helpers.
	memos := t.TempDir()
	for of, want := range map[int]string{0: "\x1b[90mGLM 5.4\x1b[0m", 1: "\x1b[90mGLM 5.4 · glm 0 of 1 helpers\x1b[0m"} {
		kept := fmt.Sprintf(`{"at":9990,"seats":{"seat-a":"zai"},"pools":{"zai":{"working":0,"of":%d}},"work":{"seat-a":{"open":0,"landed":0,"out":0}}}`, of)
		if err := os.WriteFile(filepath.Join(memos, "pool-helpers.json"), []byte(kept), 0o600); err != nil {
			t.Fatal(err)
		}
		if line := statusLine("", memos, []byte(`{"model":{"id":"glm-5.4"}}`), statusEnv, 10000); line != want {
			t.Fatalf("glm: %q", line)
		}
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
	memo := filepath.Join(memos, "pool-helpers.json")
	if err := os.WriteFile(memo, []byte(`{"at":9990,"seats":{"seat-a":"qwen4"},"pools":{"qwen4":{"working":20,"of":24}},"work":{"seat-a":{"open":34,"landed":180,"out":3}}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	in := []byte(`{"session_id":"s-3","model":{"id":"qwen4-35b-a3b"},"context_window":{"used_percentage":48}}`)
	want := "Qwen · 62 tok/s here · 831 tok/s both cards · qwen 20 of 24 helpers · context 48%\n\x1b[90m34 open tasks · 180 landed today, 3 taken out\x1b[0m"
	if line := statusLine("", memos, in, env, 10000); line != want {
		t.Fatalf("line: %q", line)
	}
	// An old memo and a gate that no longer answers print nothing of their own.
	gate.Close()
	// A Codex window has no plan windows: the week is the pool's current account, full before its reset.
	forecast := `{"fresh_until":20000,"families":{"codex":{"account_details":[{"label":"c","current":true,"meters":[{"primary":true,"used_pct":5,"reset_at":500000}]}],
"reset_walk":{"dry_at":200000,"dry_label":"c","accounts":[{"label":"c","reset_at":500000,"strand_pct":0}]}}}}`
	if err := os.WriteFile(filepath.Join(memos, "even-pace.json"), []byte(forecast), 0o600); err != nil {
		t.Fatal(err)
	}
	codex := []byte(`{"session_id":"s-4","model":{"id":"gpt-6.3-astra"},"context_window":{"used_percentage":58}}`)
	if line := statusLine("", memos, codex, env, 10000); !strings.HasPrefix(line, "\x1b[90mCodex · qwen 20 of 24 helpers · \x1b[31mweek 5%, on pace to be full ") || !strings.HasSuffix(line, "context 58% · 34 open tasks · 180 landed today, 3 taken out\x1b[0m") {
		t.Fatalf("codex: %q", line)
	}
	if line := statusLine("", memos, in, env, 10351); line != "Qwen · context 48%" {
		t.Fatalf("an old reading was shown: %q", line)
	}
	if statusLoopback("https://api.example.com") != "" || statusLoopback("http://10.0.0.1:8") != "" {
		t.Fatal("a door off this host would be asked")
	}
}

// danger: lost-data: a renamed seat running with old FLEET_CHAT_NAME would lose its statusline memos and write readings under its old name
func TestStatuslineResolvesRenamedSeat(t *testing.T) {
	home := t.TempDir()
	global := filepath.Join(home, "_global")
	memos := filepath.Join(global, ".state")
	dir := filepath.Join(memos, "statusline")
	if err := os.MkdirAll(memos, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(memos, "actors.json"),
		[]byte(`{"by_name":{"old-status":"a1"},"actors":{"a1":{"canonical_name":"new-status"}}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(memos, "pool-helpers.json"),
		[]byte(`{"at":9990,"seats":{"new-status":"claude@g"},"pools":{"claude@g":{"working":3,"of":8}},"work":{"new-status":{"open":5,"landed":7,"out":1}}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	env := func(k string) string {
		return map[string]string{"FLEET_HOME": home, "FLEET_CHAT_NAME": "old-status"}[k]
	}
	in := []byte(`{"session_id":"s-ren","model":{"id":"claude-opus-4-6"},"context_window":{"used_percentage":20}}`)
	line := statusLine(dir, memos, in, env, 10000)
	if !strings.Contains(line, "5 open tasks") || !strings.Contains(line, "3 of 8 helpers") {
		t.Fatalf("statusline missed renamed seat memos: %q", line)
	}
	raw, err := os.ReadFile(filepath.Join(dir, "new-status.json"))
	if err != nil {
		t.Fatalf("statusline did not write reading under new-status.json: %v", err)
	}
	if !strings.Contains(string(raw), `"seat":"new-status"`) {
		t.Fatalf("statusline reading kept old seat: %s", raw)
	}
}
