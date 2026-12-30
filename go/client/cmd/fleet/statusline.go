package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/ownkey"
)

// `fleetc statusline --dir DIR` is the statusLine command fleet writes into a Claude home (alive.statusline). Claude
// Code gives it a JSON document on stdin after each answer; it keeps the seat's newest reading in DIR/<seat>.json
// (written whole, by rename), at most one line a minute in DIR/<seat>.jsonl, and prints the pane's one line. No process
// is started and nothing of the transcript or the working folder is kept.
//
// A plan model's line is two: the model and its effort, the helpers working on its whole pool of what the pool may run
// (`pool-helpers.json` under --memos), the week and where the pool forecast beside it (even-pace.json) lands that account,
// the 5-hour window; then how full the context is, the cache hit, for a Claude model the session's cost at list prices,
// and the agent's own open tasks and what of its work entered main today. Grey, with a number that needs somebody in yellow or red. A local model's window (a loopback
// ANTHROPIC_BASE_URL, no plan windows) has its work on a second line and its first plain, with the speed its own gate measured
// (`/engine?for=speed`, answered from memory); no other model has a speed, as Claude Code's JSON gives none. A part that
// does not read, or is too old, is left out: never a kept or estimated number.

const (
	statusHistoryEvery = 60       // seconds between two history lines
	statusHistoryMax   = 1 << 20  // bytes at which the history moves to .jsonl.1
	statusHistoryTail  = 24 << 10 // bytes read for the pace
	statusPaceFrom     = 1800.0   // the pace looks back this far
	statusPaceLeast    = 300.0    // and needs this much
	statusInputMax     = 1 << 20
	statusPoolFresh    = 300.0 // seconds past which the pools' helpers are not shown
	statusOneMeter     = 300.0 // seconds apart two weekly resets may be and still be one account's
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
	Weeks    []statusCounted `json:"weeks,omitempty"`
}

// statusCounted is what this seat's answers cost at list prices against one account's weekly limit (named by its reset),
// counted since the percent used was From and last added to at To. The console's Capacity page reads it (plan_value.rs).
type statusCounted struct {
	ResetAt float64 `json:"reset_at"`
	USD     float64 `json:"usd"`
	From    float64 `json:"from_pct"`
	To      float64 `json:"to_pct"`
}

// statusWeeks carries the weeks still running and adds what the session's cost rose by since the kept reading. The first
// rise against a week only marks where its count starts: an idle pane redraws an old percent, an answer brings a new one.
func statusWeeks(was, read statusReading, now float64) []statusCounted {
	weeks := slices.DeleteFunc(was.Weeks, func(w statusCounted) bool { return w.ResetAt <= now })
	var before, after *float64
	week := read.SevenDay
	if read.Proxied || !strings.HasPrefix(read.Model, "claude-") || week == nil || week.ResetAt <= now || was.Session != read.Session ||
		json.Unmarshal(was.CostUSD, &before) != nil || json.Unmarshal(read.CostUSD, &after) != nil || before == nil || after == nil || *after <= *before {
		return weeks
	}
	for i := range weeks {
		if math.Abs(weeks[i].ResetAt-week.ResetAt) <= statusOneMeter {
			weeks[i].USD += *after - *before
			weeks[i].To = max(weeks[i].To, week.Used)
			return weeks
		}
	}
	return append(weeks, statusCounted{ResetAt: week.ResetAt, From: week.Used, To: week.Used})
}

type statusInput struct {
	SessionID string `json:"session_id"`
	Model     struct {
		ID          string `json:"id"`
		DisplayName string `json:"display_name"`
	} `json:"model"`
	Effort struct {
		Level string `json:"level"`
	} `json:"effort"`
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

func statusSeat(memos string, env func(string) string) string {
	raw := env("FLEET_CHAT_NAME")
	if raw == "" {
		return ""
	}
	if fh := env("FLEET_HOME"); fh != "" {
		if resolved := ownkey.CurrentName(filepath.Join(fh, envhome.Global), raw); resolved != raw {
			return resolved
		}
	}
	if memos != "" && filepath.Base(filepath.Clean(memos)) == ".state" {
		if resolved := ownkey.CurrentName(filepath.Dir(filepath.Clean(memos)), raw); resolved != raw {
			return resolved
		}
	}
	if global, err := envhome.GlobalDir(); err == nil && global != "" {
		return ownkey.CurrentName(global, raw)
	}
	return raw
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
	seat := statusSeat(memos, env)
	read := statusReading{V: 1, At: now, Seat: seat, Session: got.SessionID, Home: env("CLAUDE_CONFIG_DIR"),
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
		read.Weeks = statusWeeks(was, read, now)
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
	name := statusName(model)
	kept := statusFleet(memos, seat, now)
	helpers := kept.helpers(seat)
	var used *float64
	context := ""
	if json.Unmarshal(got.ContextWindow.Used, &used) == nil && used != nil {
		context = fmt.Sprintf("context %.0f%%", *used)
	}
	if base := statusLoopback(env("ANTHROPIC_BASE_URL")); base != "" && len(got.RateLimits) == 0 {
		if speed := statusGate(base); speed.V == 1 || name != "Codex" {
			line := statusJoin(append(append([]string{name}, statusGateSpeed(speed)...), helpers, context))
			if work := statusJoin(kept.work(seat)); work != "" {
				line += "\n" + statusGrey + work + statusPlain
			}
			return line
		}
	}
	if used != nil && *used > 85 {
		context = statusWarn(statusYellow, context)
	}
	first := append([]string{strings.TrimSpace(name + " " + got.Effort.Level), helpers}, statusUsage(read, history, statusForecast(memos, name, now), now)...)
	second := []string{context}
	var hit *float64
	if json.Unmarshal(got.PromptCache.Hit, &hit) == nil && hit != nil {
		cache := fmt.Sprintf("cache %.0f%%", *hit*100)
		if *hit < 0.8 {
			cache = statusWarn(statusYellow, cache)
		}
		second = append(second, cache)
	}
	// Claude Code prices every model at Claude's list, which is wrong for any other.
	var usd *float64
	if strings.HasPrefix(model, "claude-") && json.Unmarshal(got.Cost.USD, &usd) == nil && usd != nil && *usd >= 0.5 {
		second = append(second, fmt.Sprintf("$%.0f at API prices", *usd))
	}
	second = append(second, kept.work(seat)...)
	lines := statusGrey + statusJoin(first) + statusPlain
	if below := statusJoin(second); below != "" {
		lines += "\n" + statusGrey + below + statusPlain
	}
	return lines
}

const (
	statusGrey   = "\x1b[90m"
	statusYellow = "\x1b[33m"
	statusRed    = "\x1b[31m"
	statusPlain  = "\x1b[0m"
)

// statusWarn colours one part of a grey line.
func statusWarn(colour, part string) string { return colour + part + statusGrey }

// statusJoin is the parts that say something.
func statusJoin(parts []string) string {
	said := parts[:0]
	for _, part := range parts {
		if part != "" {
			said = append(said, part)
		}
	}
	return strings.Join(said, " · ")
}

// statusKeptFleet is what the planner's clock keeps for the status lines (`pool-helpers.json`).
type statusKeptFleet struct {
	At    float64           `json:"at"`
	Seats map[string]string `json:"seats"`
	Pools map[string]struct {
		Working int  `json:"working"`
		Of      *int `json:"of"`
	} `json:"pools"`
	Work map[string]struct {
		Open   *int `json:"open"`
		Landed *int `json:"landed"`
		Out    *int `json:"out"`
	} `json:"work"`
}

// statusFleet reads it, and nothing once it is too old.
func statusFleet(memos, seat string, now float64) (kept statusKeptFleet) {
	if memos == "" || seat == "" {
		return kept
	}
	b, err := os.ReadFile(filepath.Join(memos, "pool-helpers.json"))
	if err != nil || json.Unmarshal(b, &kept) != nil || now-kept.At > statusPoolFresh {
		return statusKeptFleet{}
	}
	return kept
}

// helpers is the helpers working on every seat of this seat's pool, of the lanes in force for that pool.
func (kept statusKeptFleet) helpers(seat string) string {
	name := kept.Seats[seat]
	pool, ok := kept.Pools[name]
	if !ok || (pool.Of != nil && *pool.Of == 0) {
		return ""
	}
	family, _, _ := strings.Cut(name, "@")
	if family == "zai" {
		family = "glm" // the pool is named for who sells it; the agents are known by the model
	}
	of := ""
	if pool.Of != nil {
		of = fmt.Sprintf(" of %d", *pool.Of)
	}
	return fmt.Sprintf("%s %d%s helpers", strings.TrimRight(family, "0123456789"), pool.Working, of)
}

// work is the seat's open tasks and what of its work entered main today; taken out above 5 in 100 of 20 or more is yellow.
func (kept statusKeptFleet) work(seat string) (parts []string) {
	own := kept.Work[seat]
	if nothing := func(n *int) bool { return n == nil || *n == 0 }; nothing(own.Open) && nothing(own.Landed) && nothing(own.Out) {
		return nil
	}
	if own.Open != nil {
		parts = append(parts, fmt.Sprintf("%d open tasks", *own.Open))
	}
	if own.Landed == nil || own.Out == nil {
		return parts
	}
	landed := fmt.Sprintf("%d landed today", *own.Landed)
	if *own.Out > 0 {
		landed += fmt.Sprintf(", %d taken out", *own.Out)
	}
	if *own.Landed >= 20 && *own.Out*20 > *own.Landed {
		landed = statusWarn(statusYellow, landed)
	}
	return append(parts, landed)
}

// statusName is the model as the line names it: "Opus 5.6" for claude-opus-5-6, "Codex" for a gpt-*, else the id's
// leading letters.
func statusName(model string) string {
	name, claude := strings.CutPrefix(model, "claude-")
	if strings.HasPrefix(name, "gpt-") {
		return "Codex"
	}
	if version, glm := strings.CutPrefix(name, "glm-"); glm {
		return "GLM " + version
	}
	version := ""
	if claude {
		name, _, _ = strings.Cut(name, "[")
		words := strings.Split(name, "-")
		name = words[0]
		var digits []string
		for _, word := range words[1:] {
			if len(word) < 3 {
				digits = append(digits, word)
			}
		}
		if len(digits) > 0 {
			version = " " + strings.Join(digits, ".")
		}
	} else if end := strings.IndexFunc(name, func(r rune) bool { return (r < 'a' || r > 'z') && (r < 'A' || r > 'Z') }); end > 0 {
		name = name[:end]
	}
	if name != "" {
		name = strings.ToUpper(name[:1]) + name[1:]
	}
	return name + version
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

// statusGateSpeed is what this window's chat writes a second and what the cards write for every seat.
func statusGateSpeed(speed statusSpeed) (parts []string) {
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
	return parts
}

type statusPool struct {
	Accounts []struct {
		Label   string `json:"label"`
		Current bool   `json:"current"`
		Meters  []struct {
			Primary bool    `json:"primary"`
			Used    float64 `json:"used_pct"`
			ResetAt float64 `json:"reset_at"`
		} `json:"meters"`
	} `json:"account_details"`
	Walk struct {
		DryAt    float64 `json:"dry_at"`
		DryLabel string  `json:"dry_label"`
		Accounts []struct {
			Label   string   `json:"label"`
			ResetAt float64  `json:"reset_at"`
			Strand  *float64 `json:"strand_pct"`
		} `json:"accounts"`
	} `json:"reset_walk"`
}

// statusForecast is the model family's pool in the planner's kept forecast, while the forecast says it is fresh.
func statusForecast(memos, name string, now float64) (pool statusPool) {
	family, _, _ := strings.Cut(name, " ")
	family = map[string]string{"Opus": "anthropic", "Sonnet": "anthropic", "Haiku": "anthropic", "Fable": "anthropic", "Codex": "codex"}[family]
	if memos == "" || family == "" {
		return pool
	}
	var kept struct {
		FreshUntil float64               `json:"fresh_until"`
		Families   map[string]statusPool `json:"families"`
	}
	b, err := os.ReadFile(filepath.Join(memos, "even-pace.json"))
	if err != nil || json.Unmarshal(b, &kept) != nil || kept.FreshUntil < now {
		return pool
	}
	pool = kept.Families[family]
	if family != "codex" {
		pool.Accounts = nil // a Claude window says its own week; the pool's current account may be another's
	}
	return pool
}

// statusWeek is the week's window and where the forecast's walk lands its account: full before the reset, or the share
// used by then. The account is the one that renews when this window does; a window that gives none (a Codex proxy's) has
// the pool's current one.
func statusWeek(week *statusWindow, pool statusPool, now float64) string {
	if week == nil {
		for _, account := range pool.Accounts {
			for _, meter := range account.Meters {
				if account.Current && meter.Primary {
					week = &statusWindow{Used: meter.Used, ResetAt: meter.ResetAt}
				}
			}
		}
	}
	if week == nil || (week.ResetAt != 0 && week.ResetAt <= now) {
		return ""
	}
	out := fmt.Sprintf("week %.0f%%", week.Used)
	day := func(at float64) string { return time.Unix(int64(at), 0).Format("Mon 3:04 PM") }
	for _, account := range pool.Walk.Accounts {
		if account.Strand == nil || math.Abs(account.ResetAt-week.ResetAt) > 120 {
			continue
		}
		if dry := pool.Walk.DryAt; account.Label == pool.Walk.DryLabel && dry > now && dry < account.ResetAt {
			return statusWarn(statusRed, out+", on pace to be full "+day(dry))
		}
		return out + fmt.Sprintf(", on pace for %.0f%% by %s", 100-*account.Strand, day(account.ResetAt))
	}
	return out
}

// statusUsage is the plan windows: the week and where it lands, then the 5-hour one, its pace, when it runs dry and
// renews.
func statusUsage(read statusReading, history []statusReading, pool statusPool, now float64) (parts []string) {
	if week := statusWeek(read.SevenDay, pool, now); week != "" {
		parts = append(parts, week)
	}
	five := read.FiveHour
	clock := func(at float64) string { return time.Unix(int64(at), 0).Format("3:04 PM") }
	if five != nil && (five.ResetAt == 0 || five.ResetAt > now) {
		var out strings.Builder
		fmt.Fprintf(&out, "5h %.0f%%", five.Used)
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
		parts = append(parts, out.String())
	}
	return parts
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
