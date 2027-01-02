package main

//	SendMessage -> Claude Code answered "No agent named 'X' is reachable.": nobody of
//	               its own has that name. Where X is an enrolled Fleet agent, this verb
//	               posts the message as `fleet dm` would (the seat's own key, never
//	               fleetd acting in the agent's name) and puts the outcome in the place
//	               of that answer.
//	ListAgents  -> this verb appends Fleet's agents to the listing the model sees,
//	               sender's project first, at most 40 lines.
//
// Why after the call and not before it: PreToolUse hooks run side by side, so a post made
// there goes out although another hook refuses the call. A refused call never reaches
// PostToolUse, and Claude Code itself has then looked for a helper, teammate or session of
// that name (seen on 2.1.358).
//
// The verb never exits 2, and where it cannot answer it prints nothing: Claude Code's own
// "No agent named" then stands. It says "Delivered" only for a row fleetd says it stored.

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

// fleetListingMark opens the section this verb appends to a ListAgents listing.
const fleetListingMark = "Fleet agents — message them with SendMessage:"

const (
	// agentBridgeCallTimeout bounds the bridge's read of its payload and its roster call.
	agentBridgeCallTimeout = 10 * time.Second
	// agentNotYet is the line by which fleetd says a stored row still waits for the rooms' writer.
	agentNotYet = "NOT DELIVERED YET"
)

var (
	// A bridged message is asked for and stored inside these, counted from the verb's start
	// and together below the row's 30 s: a hook Claude Code cuts off leaves its "not sent"
	// standing beside a message that may have gone out.
	agentPrepareWithin = 12 * time.Second
	agentPostWithin    = 24 * time.Second
	agentHearWithin    = 27 * time.Second
)

var agentSeatNameRe = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`)

// agentHookPayload is the slice of a Claude Code hook payload this verb reads.
type agentHookPayload struct {
	HookEventName string          `json:"hook_event_name"`
	ToolName      string          `json:"tool_name"`
	ToolInput     json.RawMessage `json:"tool_input"`
	ToolResponse  json.RawMessage `json:"tool_response"`
	// AgentID is set when a helper inside the session made the call.
	AgentID string `json:"agent_id"`
}

// runAgentBridge is the `fleetc agents` verb. It reads the hook payload on stdin and
// prints at most one hook JSON answer on stdout, then returns so main exits 0. Every
// failure path is a silent return: the harness sees no answer and the tool call runs.
func runAgentBridge(args []string) {
	started := time.Now()
	defer func() { _ = recover() }() // a panic must never reach the harness as exit 2
	var sockFlag, keyFlag string
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--sock":
			if i+1 < len(args) {
				i++
				sockFlag = args[i]
			}
		case "--key-file":
			if i+1 < len(args) {
				i++
				keyFlag = args[i]
			}
		}
	}
	raw, err := readStdinBounded(os.Stdin, agentBridgeCallTimeout)
	if err != nil || len(raw) == 0 {
		return
	}
	var p agentHookPayload
	if json.Unmarshal(raw, &p) != nil {
		return
	}
	socket := sockFlag
	if socket == "" {
		socket = sock.Resolve()
	}
	keyFile := keyFlag
	if keyFile == "" {
		keyFile = chatKeyPath("")
	}
	if out := agentBridgeAnswer(&p, socket, keyFile, started); out != "" {
		fmt.Println(out)
	}
}

// agentBridgeAnswer is the hook JSON for one payload, "" to leave the tool's output as it is.
func agentBridgeAnswer(p *agentHookPayload, socket, keyFile string, started time.Time) string {
	// Before the call another hook may still refuse it. A helper's own call stays Claude Code's:
	// the seat's key would send it in its parent's name.
	if p.HookEventName != "PostToolUse" || p.AgentID != "" {
		return ""
	}
	switch p.ToolName {
	case "SendMessage":
		return agentBridgeSend(p, socket, keyFile, started)
	case "ListAgents":
		return agentBridgeList(p, socket, keyFile)
	}
	return ""
}

// -- SendMessage ---------------------------------------------------------------------------------

// agentBridgeSend posts a message Claude Code had nobody for, when `to` is an enrolled Fleet
// agent, and answers the hook JSON that replaces the tool's output. It returns "" for every
// other call, which leaves Claude Code's own answer standing.
func agentBridgeSend(p *agentHookPayload, socket, keyFile string, started time.Time) string {
	to := agentToolString(p.ToolInput, "to")
	if !agentSeatNameRe.MatchString(to) {
		return ""
	}
	var resp map[string]any
	if json.Unmarshal(p.ToolResponse, &resp) != nil {
		return ""
	}
	sent, known := resp["success"].(bool)
	said, _ := resp["message"].(string)
	if !known || sent || !strings.HasPrefix(said, "No agent named '"+to+"' is reachable") {
		return ""
	}
	global := hookGlobalDir()
	if global == "" || !agentSeatEnrolled(global, to) {
		return ""
	}
	if keyFile == "" {
		return "" // no seat key: nobody to send as
	}
	// Words alone are carried: an object "message" is Claude Code's own protocol (a teammate's
	// shutdown request), and its summary is not the message.
	text := agentToolString(p.ToolInput, "message")
	if text == "" {
		return ""
	}
	res := agentPostDM(socket, keyFile, to, text, started)
	stored := false
	var answer string
	switch {
	case res.unknown:
		answer = fmt.Sprintf("Fleet was asked to carry this to %s and gave no clear answer (%s): not known whether it arrived, id %s. Look with `fleet chat read --id %s` before you send it again.", to, res.why, res.id, res.id)
	case res.why != "":
		answer = fmt.Sprintf("Fleet did not carry this to %s: %s. The message was not sent.", to, strings.TrimRight(res.why, ". "))
	case res.waits != "":
		stored = true
		answer = fmt.Sprintf("Fleet stored this for %s (id %s), but it has not reached it yet: %s. Do not send it again.", to, res.id, strings.TrimRight(res.waits, ". "))
	default:
		stored = true
		answer = fmt.Sprintf("Delivered by Fleet to %s (id %s). Its answer reaches you as a chat message.", to, res.id)
		if agentToolBool(p.ToolInput, "notify_when_idle") {
			answer += fmt.Sprintf(" To hear when %s is free, run `fleet chat wait --idle %s` in the background: it comes back at once if %s is not in a turn, and when the turn ends.", to, to, to)
		}
	}
	if res.unheard != "" {
		answer += fmt.Sprintf(" The agreement in it is not in fleetd's agreement record: %s", res.unheard)
	}
	resp["success"], resp["message"], resp["display"] = stored, answer, answer
	return agentUpdatedOutput(resp)
}

// agentUpdatedOutput is the hook answer that puts `resp` in the place of the tool's output.
func agentUpdatedOutput(resp map[string]any) string {
	raw, err := json.Marshal(map[string]any{
		"hookSpecificOutput": map[string]any{
			"hookEventName":     "PostToolUse",
			"updatedToolOutput": resp,
		},
	})
	if err != nil {
		return ""
	}
	return string(raw)
}

// agentSeatEnrolled reports whether `name` has a Fleet seat record in this home: the
// front's seat register (`<global>/fleetd-front/seats/<name>.json`), with the older
// `.state` layout as a fallback. A record's presence is what `fleet dm` itself would
// find; its own rules (closed room, loop, liveness) still judge the send.
func agentSeatEnrolled(global, name string) bool {
	for _, dir := range []string{
		filepath.Join(global, "fleetd-front", "seats"),
		filepath.Join(global, ".state", "seats"),
	} {
		if st, err := os.Stat(filepath.Join(dir, name+".json")); err == nil && !st.IsDir() {
			return true
		}
	}
	return false
}

// agentSeatRecord reads one seat record's fields (project, family, ...) from the same
// two layouts; nil when absent or unreadable.
func agentSeatRecord(global, name string) map[string]any {
	for _, dir := range []string{
		filepath.Join(global, "fleetd-front", "seats"),
		filepath.Join(global, ".state", "seats"),
	} {
		raw, err := os.ReadFile(filepath.Join(dir, name+".json"))
		if err != nil {
			continue
		}
		var doc map[string]any
		if json.Unmarshal(raw, &doc) == nil {
			return doc
		}
	}
	return nil
}

// -- ListAgents ---------------------------------------------------------------------------------

// agentBridgeList appends Fleet's enrolled, messageable agents to the ListAgents output
// the model sees. Any failure leaves the original listing untouched.
func agentBridgeList(p *agentHookPayload, socket, keyFile string) string {
	listing := agentListingText(p.ToolResponse)
	if listing == "" {
		return ""
	}
	global := hookGlobalDir()
	if global == "" || socket == "" || keyFile == "" {
		return ""
	}
	answer, err := cliCallKey(socket, []string{"seat", "list", "--json"}, false, nil, keyFile, agentBridgeCallTimeout)
	if err != nil || answer.RC != 0 || answer.Exec != nil || len(answer.Lines) == 0 {
		return ""
	}
	var doc struct {
		Seats []struct {
			Seat     string `json:"seat"`
			Program  string `json:"program"`
			State    string `json:"state"`
			PaneHost string `json:"pane_host"`
		} `json:"seats"`
	}
	if json.Unmarshal([]byte(answer.Lines[0]), &doc) != nil {
		return ""
	}
	me := os.Getenv("FLEET_CHAT_NAME")
	mine := ""
	if me != "" {
		if rec := agentSeatRecord(global, me); rec != nil {
			mine, _ = rec["project"].(string)
		}
	}
	type fleetAgent struct {
		name, program, state string
		down                 bool
	}
	var own, other, down []fleetAgent
	for _, s := range doc.Seats {
		// A name Claude Code lists itself is its own: SendMessage reaches that one, not Fleet's.
		if s.Seat == "" || s.Seat == me || agentListingHasName(listing, s.Seat) {
			continue
		}
		var project string
		if rec := agentSeatRecord(global, s.Seat); rec != nil {
			project, _ = rec["project"].(string)
		}
		a := fleetAgent{name: s.Seat, program: s.Program, state: agentStateWord(s.State)}
		// The two states by which a dm calls its reader down (fleetd-chat `down_verdict`); a seat with no window is started
		// by the message itself.
		a.down = (s.State == "Gone" || s.State == "Crashed") && s.PaneHost != "headless"
		switch {
		case a.down:
			down = append(down, a)
		case mine != "" && project == mine:
			own = append(own, a)
		default:
			other = append(other, a)
		}
	}
	agents := append(append(own, other...), down...)
	if len(agents) == 0 {
		return ""
	}
	// At most 40 appended lines: one header plus up to 38 rows and a "+N more" tail.
	const maxAppended = 40
	var b strings.Builder
	b.WriteString(fleetListingMark)
	b.WriteString("\n")
	shown, extra := agents, 0
	if len(shown)+2 > maxAppended {
		extra = len(shown) - (maxAppended - 2)
		shown = shown[:maxAppended-2]
	}
	for _, a := range shown {
		reach := "message it with SendMessage"
		if a.down {
			reach = "no message reaches it now"
		}
		program := a.program
		if program == "" {
			program = "agent"
		}
		fmt.Fprintf(&b, "  %s  ·  %s  ·  %s  ·  %s\n", a.name, program, a.state, reach)
	}
	if extra > 0 {
		fmt.Fprintf(&b, "  … and %d more Fleet agents\n", extra)
	}
	var resp map[string]any
	if json.Unmarshal(p.ToolResponse, &resp) != nil {
		return ""
	}
	resp["listing"] = listing + "\n\n" + strings.TrimRight(b.String(), "\n")
	return agentUpdatedOutput(resp)
}

// agentStateWord is fleet's own state of an agent as one word: "Listening" is listening, "On another computer"
// on-another-computer.
func agentStateWord(state string) string {
	if words := strings.Fields(strings.ToLower(state)); len(words) > 0 {
		return strings.Join(words, "-")
	}
	return "unknown"
}

// agentListingText pulls the listing string out of a ListAgents tool_response, which is
// either the string itself or an object carrying "listing".
func agentListingText(raw json.RawMessage) string {
	if len(raw) == 0 {
		return ""
	}
	var s string
	if json.Unmarshal(raw, &s) == nil {
		return s
	}
	var obj map[string]any
	if json.Unmarshal(raw, &obj) != nil {
		return ""
	}
	listing, _ := obj["listing"].(string)
	return listing
}

// agentListingHasName reports whether a ListAgents listing has a row for `name`: the first
// word of a line.
func agentListingHasName(listing, name string) bool {
	for _, line := range strings.Split(listing, "\n") {
		if words := strings.Fields(line); len(words) > 0 && words[0] == name {
			return true
		}
	}
	return false
}

// -- posting ------------------------------------------------------------------------------------

// agentDMResult is what one bridged `fleet dm` came to. With no `why` the row `id` is stored,
// and `waits` says what still keeps it from its reader; `unknown` says it may be stored (fleetd was asked to, and did not say); else it is not.
type agentDMResult struct {
	id      string
	why     string
	waits   string
	unknown bool
	// unheard is why an agreement in the stored text is not in fleetd's agreement record.
	unheard string
}

func agentNotSent(why string) agentDMResult {
	if why = strings.TrimSpace(why); why == "" {
		why = "it named no reason"
	}
	return agentDMResult{why: why}
}

// agentPostDM posts `text` to seat `to` exactly the way `fleet chat dm` does — the same
// two-phase signed chat.post_prepare/chat.post under the caller's own seat key — but
// returns the outcome instead of printing and exiting, because a hook must answer in
// band. The seat's own name is its key's; fleetd never acts in the agent's name.
func agentPostDM(socket, keyFile, to, text string, started time.Time) agentDMResult {
	if socket == "" {
		return agentNotSent("no fleetd socket path")
	}
	key, err := seatkey.Load(keyFile)
	if err != nil {
		return agentNotSent(err.Error())
	}
	idBytes := make([]byte, 6)
	if _, err := rand.Read(idBytes); err != nil {
		return agentNotSent(err.Error())
	}
	rowID := hex.EncodeToString(idBytes)
	fields := chatPostFields("dm", []string{to}, &text)
	fields["id"] = rowID
	resp, err := chatRetryUntil(socket, keyFile, agentBridgeCallTimeout, started.Add(agentPrepareWithin), true, proto.Request{Op: "chat.post_prepare", Fields: fields})
	if err != nil {
		return agentNotSent("Fleet could not be reached (" + err.Error() + ")")
	}
	if !resp.OK {
		return agentNotSent(resp.Text())
	}
	var prepared struct {
		Row     map[string]any `json:"row"`
		Room    string         `json:"room"`
		Typed   bool           `json:"typed"`
		To      *string        `json:"to"`
		SignHex string         `json:"sign_hex"`
		Notes   []string       `json:"notes"`
		RC      int            `json:"rc"`
		Before  []chatRow      `json:"before"`
	}
	if err := json.Unmarshal(resp.Data, &prepared); err != nil {
		return agentNotSent("chat.post_prepare answer: " + err.Error())
	}
	if prepared.Row == nil {
		return agentNotSent(strings.Join(prepared.Notes, "; "))
	}
	if id, ok := prepared.Row["id"].(string); ok && id != "" {
		rowID = id
	}
	body, err := hex.DecodeString(prepared.SignHex)
	if err != nil {
		return agentNotSent("chat.post_prepare answered bytes that are not hex")
	}
	sig, err := key.SignRow(body)
	if err != nil {
		return agentNotSent(err.Error())
	}
	until := started.Add(agentPostWithin)
	// Rows fleetd built ahead of this one (a meld's agreement blocks) commit first, the
	// way chatCommitRow does — but a failure here is an answer, never an exit.
	var blocks []*chatBlock
	for _, row := range prepared.Before {
		block, err := agentCommitBefore(socket, keyFile, row, until)
		if err != nil {
			return agentNotSent(err.Error())
		}
		blocks = append(blocks, block)
	}
	commit := map[string]any{"row": prepared.Row, "room": prepared.Room, "sig": sig, "typed": prepared.Typed}
	if prepared.To != nil {
		commit["to"] = *prepared.To
	}
	unknown := func(why string) agentDMResult { return agentDMResult{id: rowID, why: why, unknown: true} }
	resp, err = chatRetryUntil(socket, keyFile, agentBridgeCallTimeout, until, true, proto.Request{Op: "chat.post", Fields: commit})
	if err != nil {
		return unknown(err.Error())
	}
	if !resp.OK {
		// A front that timed out or lost its worker did not answer the post; an earlier try may have stored it.
		if frontNoAnswerResponse(resp) {
			return unknown(strings.TrimSpace(resp.Text()))
		}
		return agentNotSent(resp.Text())
	}
	var data chatPosted
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		return unknown("chat.post answer: " + err.Error())
	}
	if data.refused() {
		return agentNotSent(strings.Join(data.Notes, "; "))
	}
	if data.Room == nil {
		return unknown("its answer names no room")
	}
	// A stored row's own outcome on a commit, and those of the rows before it, as the typed command tells them.
	stored := agentDMResult{id: rowID, unheard: agentHearBlocks(chatTransport{sock: socket, keyFile: keyFile, timeoutMs: 2000}, append(blocks, data.Block), started.Add(agentHearWithin))}
	if data.RC != 0 { // stored, and the notes say the reader is down
		stored.waits = strings.Join(data.Notes, "; ")
		if stored.waits == "" {
			stored.waits = fmt.Sprintf("fleetd answered rc %d and no reason", data.RC)
		}
	}
	for _, line := range data.Lines {
		if strings.Contains(line, agentNotYet) {
			stored.waits = line
		}
	}
	return stored
}

// agentCommitBefore is chatCommitRowFor's commit without its prints and exits: sign the
// row fleetd built and post it, answering an error the caller can turn into a plain
// "not sent" instead of a blocked tool call. It answers the row's outcome block still to be told, nil for none.
func agentCommitBefore(socket, keyFile string, row chatRow, until time.Time) (*chatBlock, error) {
	key, err := seatkey.Load(keyFile)
	if err != nil {
		return nil, err
	}
	body, err := hex.DecodeString(row.SignHex)
	if err != nil {
		return nil, fmt.Errorf("fleetd answered row bytes that are not hex")
	}
	sig, err := key.SignRow(body)
	if err != nil {
		return nil, err
	}
	commit := map[string]any{"row": row.Row, "room": row.Room, "sig": sig, "meld": true}
	resp, err := chatRetryUntil(socket, keyFile, agentBridgeCallTimeout, until, true, proto.Request{Op: "chat.post", Fields: commit})
	if err != nil {
		return nil, fmt.Errorf("row %v: outcome unknown: %w", row.Row["id"], err)
	}
	if !resp.OK {
		return nil, fmt.Errorf("%s", resp.Text())
	}
	var data chatPosted
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		return nil, fmt.Errorf("chat.post answer: %w", err)
	}
	if data.refused() {
		return nil, fmt.Errorf("%s", chatRefusedNote(data.Notes))
	}
	if row.Block != nil {
		return nil, nil // fleetd named it before the post
	}
	return data.Block, nil
}

// agentHearBlocks tells fleetd's agreement record the outcomes already posted rows hold, by the typed command's own
// chatHearBlockFor, and answers why one did not get there. The answer must leave before Claude Code cuts the hook off, so a
// telling that outlasts `until` is said to be not known.
func agentHearBlocks(t chatTransport, blocks []*chatBlock, until time.Time) string {
	scope, _ := chatResolveFabScope(chatFabScope{})
	done := make(chan string, 1)
	go func() {
		var why []string
		for _, block := range blocks {
			if block == nil {
				continue
			}
			if err := chatHearBlockFor(t, block, scope); err != nil {
				why = append(why, strings.TrimSpace(err.Error()+" "+block.Unheard))
			}
		}
		done <- strings.Join(why, "; ")
	}()
	select {
	case why := <-done:
		return why
	case <-time.After(time.Until(until)):
		return "fleetd did not say in time whether it heard it; send the outcome again by `fleet chat dm`"
	}
}

// -- small helpers --------------------------------------------------------------------------------

// agentToolString reads a string field out of a hook payload's tool_input object.
func agentToolString(raw json.RawMessage, key string) string {
	var obj map[string]any
	if json.Unmarshal(raw, &obj) != nil {
		return ""
	}
	s, _ := obj[key].(string)
	return s
}

func agentToolBool(raw json.RawMessage, key string) bool {
	var obj map[string]any
	if json.Unmarshal(raw, &obj) != nil {
		return false
	}
	b, _ := obj[key].(bool)
	return b
}
