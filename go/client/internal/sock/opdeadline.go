package sock


import (
	"encoding/json"
	"os"
	"path/filepath"
)

// OpDeadlineReadDefaultMs is the read budget "*" names: the --timeout default every read op always had.
const OpDeadlineReadDefaultMs = 2000

// OpDeadlineWriteMs is the budget a write verb gets over the handler deadline default (fleetd.handler_timeout_s,
// 30 s): the front answers handler_deadline at the deadline, so the client must still be listening to read it.
const OpDeadlineWriteMs = 30000

// OpDeadlineWorkMs covers the work.* verbs whose route deadline_s is 100 s (ledger/routes-duty1.jsonl): the
// client floor those verbs already carry elsewhere is workLeaseTimeout (120 s); the same bound here.
const OpDeadlineWorkMs = 120000

// DefaultOpDeadlines is the catalog client.op_deadline_ms default, op -> whole ms ("*" the rest): every route the
// ledger marks mutating or writes_by_request at its handler deadline, "*" at the read default. The catalog side is
// held to the route ledger by rust/crates/fleetd-front/tests/client_op_deadline.rs; an op the ledger gains is
// added here by the same patch.
var DefaultOpDeadlines = map[string]int{
	"*":                     OpDeadlineReadDefaultMs,
	"chat.ack":              OpDeadlineWriteMs,
	"chat.disown":           OpDeadlineWriteMs,
	"chat.join":             OpDeadlineWriteMs,
	"chat.log_flush":        OpDeadlineWriteMs,
	"chat.meld":             OpDeadlineWriteMs,
	"chat.pending":          OpDeadlineWriteMs,
	"chat.post":             OpDeadlineWriteMs,
	"chat.post_prepare":     OpDeadlineWriteMs,
	"chat.react":            OpDeadlineWriteMs,
	"chat.redact":           OpDeadlineWriteMs,
	"chat.rename":           OpDeadlineWriteMs,
	"chat.restore_journal":  OpDeadlineWriteMs,
	"chat.rung":             OpDeadlineWriteMs,
	"chat.wait_carry":       OpDeadlineWriteMs,
	"chat.wait_down":        OpDeadlineWriteMs,
	"cli.run":               OpDeadlineWriteMs,
	"events.append":         OpDeadlineWriteMs,
	"identity.add":          OpDeadlineWriteMs,
	"identity.grant":        OpDeadlineWriteMs,
	"identity.reconcile":    OpDeadlineWriteMs,
	"identity.revoke":       OpDeadlineWriteMs,
	"identity.scope.issue":  OpDeadlineWriteMs,
	"identity.scope.retire": OpDeadlineWriteMs,
	"land.admit":            OpDeadlineWriteMs,
	"machine.key.rotate":    OpDeadlineWriteMs,
	"meld.block":            OpDeadlineWriteMs,
	"owner.run":             OpDeadlineWriteMs,
	"pause.cmd":             OpDeadlineWriteMs,
	"session.open":          OpDeadlineWriteMs,
	"settings.cli_write":    OpDeadlineWriteMs,
	"settings.revert":       OpDeadlineWriteMs,
	"settings.set":          OpDeadlineWriteMs,
	"store.command":         OpDeadlineWriteMs,
	"task.add":              OpDeadlineWriteMs,
	"task.claim":            OpDeadlineWriteMs,
	"task.close":            OpDeadlineWriteMs,
	"task.comment":          OpDeadlineWriteMs,
	"task.handoff":          OpDeadlineWriteMs,
	"task.observed":         OpDeadlineWriteMs,
	"task.place":            OpDeadlineWriteMs,
	"task.report":           OpDeadlineWriteMs,
	"task.standdown":        OpDeadlineWriteMs,
	"task.update":           OpDeadlineWriteMs,
	"work.claim":            OpDeadlineWorkMs,
	"work.gc":               OpDeadlineWorkMs,
	"work.peek":             OpDeadlineWorkMs,
	"work.reap":             OpDeadlineWorkMs,
	"work.release":          OpDeadlineWorkMs,
	"work.stash":            OpDeadlineWorkMs,
}

// OpDeadlineMs is the op's read deadline in ms: the catalog setting client.op_deadline_ms over the compiled
// default. A named op — one the merged map carries past the "*" rest — is then floored at the handler deadline
// the same settings files name (fleetd.handler_deadlines_s[op], else fleetd.handler_timeout_s), so a raised
// handler deadline is never cut by the client's own budget. A route's own deadline_s is no setting; the compiled
// work.* entry covers the ledger's only write routes that carry one.
func OpDeadlineMs(sockPath, op string) int {
	settings := opSettings(sockPath)
	deadlines := make(map[string]int, len(DefaultOpDeadlines)+8)
	for op, ms := range DefaultOpDeadlines {
		deadlines[op] = ms
	}
	if raw, ok := settings["client.op_deadline_ms"]; ok {
		var over map[string]int
		if json.Unmarshal(raw, &over) == nil {
			for op, ms := range over {
				if ms > 0 {
					deadlines[op] = ms
				}
			}
		}
	}
	ms, named := deadlines[op]
	if !named {
		ms = deadlines["*"]
	}
	if named {
		if floor := handlerDeadlineMs(settings, op); floor > ms {
			ms = floor
		}
	}
	return ms
}

// handlerDeadlineMs is the handler deadline the settings files name for op, in ms: its
// fleetd.handler_deadlines_s entry, else fleetd.handler_timeout_s; 0 when neither parses.
func handlerDeadlineMs(settings map[string]json.RawMessage, op string) int {
	if raw, ok := settings["fleetd.handler_deadlines_s"]; ok {
		var byOp map[string]float64
		if json.Unmarshal(raw, &byOp) == nil {
			if s, ok := byOp[op]; ok && s > 0 {
				return int(s*1000 + 0.5)
			}
		}
	}
	if raw, ok := settings["fleetd.handler_timeout_s"]; ok {
		var s float64
		if json.Unmarshal(raw, &s) == nil && s > 0 {
			return int(s*1000 + 0.5)
		}
	}
	return 0
}

// opSettings reads the fleet settings the way hookcount does: the folded overrides envelope
// (<state_root>/settings-overrides.json {"version": N, "values": {...}}) wins over the flat
// <state_root>/settings.json {key: value}; a layer that is absent or does not parse falls through.
func opSettings(sockPath string) map[string]json.RawMessage {
	if sockPath == "" {
		return nil // no socket, no state root: the compiled defaults answer
	}
	root := StateRoot(sockPath)
	out := map[string]json.RawMessage{}
	for _, name := range []string{"settings.json", "settings-overrides.json"} {
		raw, err := os.ReadFile(filepath.Join(root, name))
		if err != nil {
			continue
		}
		var doc map[string]json.RawMessage
		if name == "settings-overrides.json" {
			var folded struct {
				Values map[string]json.RawMessage `json:"values"`
			}
			if json.Unmarshal(raw, &folded) != nil {
				continue
			}
			doc = folded.Values
		} else if json.Unmarshal(raw, &doc) != nil {
			continue
		}
		for k, v := range doc {
			out[k] = v
		}
	}
	return out
}
