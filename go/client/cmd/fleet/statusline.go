package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"
)

// `fleetc statusline --dir DIR` is the statusLine command fleet writes into a Claude home (alive.statusline). Claude
// Code gives it a JSON document on stdin after each answer; it keeps the seat's newest reading in DIR/<seat>.json
// (written whole, by rename), at most one line a minute in DIR/<seat>.jsonl, and prints the pane's one line. No process
// is started and nothing of the transcript or the working folder is kept.
//
// A local model's window (a loopback ANTHROPIC_BASE_URL, no plan windows) shows instead what its own gate measured
// (`/engine?for=speed`, answered from memory), the helpers of fleet's free-slots memo under --memos, and how full the
// context is. A part that does not read, or is over a minute old, is left out: never a kept or estimated number.
// A remote model's speed is not shown: Claude Code's JSON has no running total of written tokens (its
// context_window.total_output_tokens is the last answer's).

const (
	statusHistoryEvery = 60       // seconds between two history lines
	statusHistoryMax   = 1 << 20  // bytes at which the history moves to .jsonl.1
	statusHistoryTail  = 24 << 10 // bytes read for the pace
	statusPaceFrom     = 1800.0   // the pace looks back this far
	statusPaceLeast    = 300.0    // and needs this much
	statusInputMax     = 1 << 20
	statusFresh        = 60.0 // seconds past which a count is not shown
	statusGateWait     = 300 * time.Millisecond
)

type statusWindow struct {
	Used    float64 `json:"used_pct"`
	ResetAt float64 `json:"reset_at,omitempty"`
}

// statusReading is one kept reading. At is when the figures last moved with an answer: a redraw of the same figures keeps
// it, so an agent that has not answered reads as old as its last answer.
type statusReading struct {
	V        int             `json:"v"`
	At       float64         `json:"at"`
	Seat     string          `json:"seat"`
	Session  string          `json:"session,omitempty"`
	Home     string          `json:"home,omitempty"`
	Proxied  bool            `json:"proxied,omitempty"`
	Model    string          `json:"model,omitempty"`
	FiveHour *statusWindow   `json:"five_hour,omitempty"`
	SevenDay *statusWindow   `json:"seven_day,omitempty"`
	CostUSD  json.RawMessage `json:"cost_usd,omitempty"`
	APIMs    float64         `json:"api_ms,omitempty"`
	Context  json.RawMessage `json:"context_pct,omitempty"`
	CacheHit json.RawMessage `json:"cache_hit_ratio,omitempty"`
	Misses   json.RawMessage `json:"cache_misses,omitempty"`
	LastMiss json.RawMessage `json:"cache_last_miss,omitempty"`
	Logged   float64         `json:"logged,omitempty"`
}

type statusInput struct {
	SessionID string `json:"session_id"`
	Cwd       string `json:"cwd"`
	Workspace struct {
		CurrentDir string `json:"current_dir"`
	} `json:"workspace"`
	Model struct {
		ID          string `json:"id"`
		DisplayName string `json:"display_name"`
	} `json:"model"`
	RateLimits map[string]struct {
		Used     *float64        `json:"used_percentage"`
		ResetsAt json.RawMessage `json:"resets_at"`
	} `json:"rate_limits"`
	Cost struct {
		USD   json.RawMessage `json:"total_cost_usd"`
		APIMs float64         `json:"total_api_duration_ms"`
	} `json:"cost"`
	ContextWindow struct {
		Used json.RawMessage `json:"used_percentage"`
	} `json:"context_window"`
	PromptCache struct {
		Hit      json.RawMessage `json:"hit_ratio"`
		Misses   json.RawMessage `json:"misses"`
		LastMiss struct {
			Causes json.RawMessage `json:"causes"`
		} `json:"last_miss_cause"`
	} `json:"prompt_cache"`
}

// statusEpoch reads a reset instant as seconds: a number (seconds or milliseconds) or an RFC 3339 text.
func statusEpoch(raw json.RawMessage) float64 {
	var n float64
	if json.Unmarshal(raw, &n) == nil {
		if n > 1e11 {
			n /= 1000
		}
		return n
	}
	var s string
	if json.Unmarshal(raw, &s) == nil {
		if t, err := time.Parse(time.RFC3339, s); err == nil {
			return float64(t.Unix())
		}
	}
	return 0
}

// statusKey is a seat's file name: its chat name, else its session.
func statusKey(seat, session string) string {
	name := seat
	if name == "" {
		name = session
	}
	name = strings.Map(func(r rune) rune {
		if r == '-' || r == '_' || r == '.' || (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9') {
			return r
		}
		return '_'
	}, name)
	name = strings.TrimLeft(name, ".")
	if len(name) > 96 {
		name = name[:96]
	}
	if name == "" {
		return "unnamed"
	}
	return name
}

func statusSame(a, b *statusWindow) bool {
	return (a == nil && b == nil) || (a != nil && b != nil && *a == *b)
}

func runStatusline(args []string) {
	dir, memos := "", ""
	for i := 0; i+1 < len(args); i += 2 {
		switch args[i] {
		case "--dir":
			dir = args[i+1]
		case "--memos":
			memos = args[i+1]
		}
	}
	in, err := io.ReadAll(io.LimitReader(os.Stdin, statusInputMax))
	if err != nil {
		return
	}
	line := statusLine(dir, memos, in, os.Getenv, float64(time.Now().UnixNano())/1e9)
	if line != "" {
		fmt.Println(line)
	}
}

// statusLine keeps the reading `in` carries under `dir` and returns the pane's line. A file that cannot be written costs
// the record, never the line.
func statusLine(dir, memos string, in []byte, env func(string) string, now float64) string {
	var got statusInput
	if json.Unmarshal(in, &got) != nil {
		return ""
	}
	model := got.Model.ID
	if model == "" {
		model = got.Model.DisplayName
	}
	folder := got.Workspace.CurrentDir
	if folder == "" {
		folder = got.Cwd
	}
	if home := env("HOME"); home != "" && (folder == home || strings.HasPrefix(folder, home+"/")) {
		folder = "~" + folder[len(home):]
	}
	head := strings.TrimPrefix(model, "claude-") + " | " + folder

	read := statusReading{V: 1, At: now, Seat: env("FLEET_CHAT_NAME"), Session: got.SessionID, Home: env("CLAUDE_CONFIG_DIR"),
		Proxied: env("ANTHROPIC_BASE_URL") != "", Model: model, CostUSD: got.Cost.USD, APIMs: got.Cost.APIMs,
		Context: got.ContextWindow.Used, CacheHit: got.PromptCache.Hit, Misses: got.PromptCache.Misses,
		LastMiss: got.PromptCache.LastMiss.Causes}
	window := func(name string) *statusWindow {
		w, ok := got.RateLimits[name]
		if !ok || w.Used == nil {
			return nil
		}
		return &statusWindow{Used: *w.Used, ResetAt: statusEpoch(w.ResetsAt)}
	}
	read.FiveHour, read.SevenDay = window("five_hour"), window("seven_day")

	var history []statusReading
	if dir != "" {
		key := statusKey(read.Seat, read.Session)
		newest, log := filepath.Join(dir, key+".json"), filepath.Join(dir, key+".jsonl")
		var was statusReading
		if b, err := os.ReadFile(newest); err == nil && json.Unmarshal(b, &was) == nil {
			read.Logged = was.Logged
			if was.Session == read.Session && was.APIMs == read.APIMs && statusSame(was.FiveHour, read.FiveHour) &&
				statusSame(was.SevenDay, read.SevenDay) {
				read.At = was.At
			}
		}
		history = statusTail(log)
		due := now-read.Logged >= statusHistoryEvery
		if due {
			read.Logged = now
		}
		if b, err := json.Marshal(read); err == nil {
			statusKeep(dir, newest, b)
			if due {
				statusAppend(log, b)
			}
		}
	}
	if base := statusLoopback(env("ANTHROPIC_BASE_URL")); base != "" && len(got.RateLimits) == 0 {
		return statusLocal(model, base, memos, env("FLEET_CHAT_NAME"), got.ContextWindow.Used, now)
	}
	return head + statusUsage(read, history, now)
}

// statusLoopback is the root of a model door on this host, or "": nothing else is asked for a speed.
func statusLoopback(base string) string {
	u, err := url.Parse(base)
	if err != nil || u.Scheme != "http" {
		return ""
	}
	if ip := net.ParseIP(u.Hostname()); u.Hostname() != "localhost" && (ip == nil || !ip.IsLoopback()) {
		return ""
	}
	return "http://" + u.Host
}

type statusSpeed struct {
	V     int `json:"v"`
	Cards []struct {
		All *float64 `json:"tok_s_all_seats"`
	} `json:"cards"`
	Agents []struct {
		Kind    string   `json:"kind"`
		Writing *float64 `json:"tok_s_writing"`
	} `json:"agents"`
}

// statusGate asks the gate once; anything but its v1 answer in time reads as nothing.
func statusGate(base string) (got statusSpeed) {
	client := http.Client{Timeout: statusGateWait, Transport: &http.Transport{Proxy: nil}}
	answer, err := client.Get(base + "/engine?for=speed")
	if err != nil {
		return got
	}
	defer answer.Body.Close()
	var read statusSpeed
	if answer.StatusCode != http.StatusOK || json.NewDecoder(io.LimitReader(answer.Body, statusInputMax)).Decode(&read) != nil || read.V != 1 {
		return got
	}
	return read
}

// statusLocal is a local model's line: what this window's chat writes a second, what the cards write for every seat,
// the helpers running, and the context.
func statusLocal(model, base, memos, seat string, context json.RawMessage, now float64) string {
	name := model
	if end := strings.IndexFunc(model, func(r rune) bool { return (r < 'a' || r > 'z') && (r < 'A' || r > 'Z') }); end > 0 {
		name = model[:end]
	}
	if name != "" {
		name = strings.ToUpper(name[:1]) + name[1:]
	}
	parts := []string{name}
	speed := statusGate(base)
	for _, agent := range speed.Agents {
		if agent.Kind == "main" && agent.Writing != nil {
			parts = append(parts, fmt.Sprintf("%.0f tok/s here", *agent.Writing))
			break
		}
	}
	all, read := 0.0, 0
	for _, card := range speed.Cards {
		if card.All != nil {
			all, read = all+*card.All, read+1
		}
	}
	if read > 0 && read == len(speed.Cards) {
		of := "all cards"
		if read == 2 {
			of = "both cards"
		}
		parts = append(parts, fmt.Sprintf("%.0f tok/s %s", all, of))
	}
	if memos != "" && seat != "" {
		var memo struct {
			At      float64 `json:"at"`
			Working *int    `json:"working"`
			Of      *int    `json:"effective"`
		}
		b, err := os.ReadFile(filepath.Join(memos, "stopguard-slots-"+statusKey(seat, "")+".json"))
		if err == nil && json.Unmarshal(b, &memo) == nil && now-memo.At <= statusFresh && memo.Working != nil && memo.Of != nil {
			parts = append(parts, fmt.Sprintf("%d of %d helpers", *memo.Working, *memo.Of))
		}
	}
	var used *float64
	if json.Unmarshal(context, &used) == nil && used != nil {
		parts = append(parts, fmt.Sprintf("context %.0f%%", *used))
	}
	return strings.Join(parts, " · ")
}

// statusUsage is the line's second half: the 5-hour window, its pace, when it runs dry and renews, and the week.
func statusUsage(read statusReading, history []statusReading, now float64) string {
	five, week := read.FiveHour, read.SevenDay
	var out strings.Builder
	clock := func(at float64) string { return time.Unix(int64(at), 0).Format("3:04 PM") }
	if five != nil && (five.ResetAt == 0 || five.ResetAt > now) {
		fmt.Fprintf(&out, " · 5h %.0f%%", five.Used)
		for _, was := range history {
			w := was.FiveHour
			if w == nil || w.ResetAt-five.ResetAt > 120 || five.ResetAt-w.ResetAt > 120 || w.Used > five.Used ||
				now-was.At > statusPaceFrom || now-was.At < statusPaceLeast {
				continue
			}
			pace := (five.Used - w.Used) / (now - was.At) * 3600
			fmt.Fprintf(&out, ", %.0f%%/h", pace)
			if pace > 0 && five.Used < 100 {
				if dry := now + (100-five.Used)/pace*3600; five.ResetAt == 0 || dry < five.ResetAt {
					fmt.Fprintf(&out, ", full %s", clock(dry))
				}
			}
			break
		}
		if five.ResetAt > 0 {
			fmt.Fprintf(&out, ", renews %s", clock(five.ResetAt))
		}
	}
	if week != nil && (week.ResetAt == 0 || week.ResetAt > now) {
		fmt.Fprintf(&out, " · week %.0f%%", week.Used)
	}
	return out.String()
}

// statusTail is the history's last lines, oldest first; the first line of a cut read does not parse and is skipped.
func statusTail(path string) []statusReading {
	f, err := os.Open(path)
	if err != nil {
		return nil
	}
	defer f.Close()
	if info, err := f.Stat(); err == nil && info.Size() > statusHistoryTail {
		if _, err := f.Seek(-statusHistoryTail, io.SeekEnd); err != nil {
			return nil
		}
	}
	b, err := io.ReadAll(f)
	if err != nil {
		return nil
	}
	var out []statusReading
	for _, line := range bytes.Split(b, []byte("\n")) {
		var r statusReading
		if len(line) > 0 && json.Unmarshal(line, &r) == nil {
			out = append(out, r)
		}
	}
	return out
}

func statusKeep(dir, path string, b []byte) {
	tmp := fmt.Sprintf("%s.%d.tmp", path, os.Getpid())
	if os.WriteFile(tmp, b, 0o600) != nil {
		if os.MkdirAll(dir, 0o700) != nil || os.WriteFile(tmp, b, 0o600) != nil {
			return
		}
	}
	if os.Rename(tmp, path) != nil {
		os.Remove(tmp)
	}
}

func statusAppend(path string, b []byte) {
	if info, err := os.Stat(path); err == nil && info.Size() > statusHistoryMax {
		os.Rename(path, path+".1")
	}
	f, err := os.OpenFile(path, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600)
	if err != nil {
		return
	}
	defer f.Close()
	f.Write(append(b, '\n'))
}
