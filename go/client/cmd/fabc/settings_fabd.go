package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

// fabdAsk is the front's word that a fab key is read by fabd alone, from its own settings: the one call this client makes
// there, with the caller's own binding. The front writes no override of such a key (it would read as set and change
// nothing) and lends no right of its own.
type fabdAsk struct {
	Op      string          `json:"op"`
	Key     string          `json:"key"`
	Reads   string          `json:"reads"` // live, or start: only as fabd starts
	Value   json.RawMessage `json:"value"`
	Because string          `json:"because"`
	Default json.RawMessage `json:"default"`
	JSON    bool            `json:"json"`
}

// saySettings prints the front's answer to a settings tail and exits its rc; a fabd ask is made and exits as fabd answers.
func saySettings(raw json.RawMessage) int {
	var data struct {
		RC   int      `json:"rc"`
		Out  []string `json:"out"`
		Err  []string `json:"err"`
		Fabd *fabdAsk `json:"fabd"`
	}
	if err := json.Unmarshal(raw, &data); err != nil {
		return die("fab: settings answer: " + err.Error())
	}
	for _, line := range data.Out {
		fmt.Println(line)
	}
	if data.Fabd != nil {
		return askFabd(data.Fabd) // rc and err are for a client that does not know this field
	}
	for _, line := range data.Err {
		fmt.Fprintln(os.Stderr, line)
	}
	if data.RC < 0 || data.RC > 255 {
		data.RC = 2
	}
	return data.RC
}

func askFabd(ask *fabdAsk) int {
	fields, nothing := map[string]any{"key": ask.Key}, "nothing read"
	set := ask.Op == "config.set"
	if set {
		fields["value"], fields["because"], nothing = ask.Value, ask.Because, "nothing written"
	} else if ask.Op != "config.get" {
		return die("fab: settings: the front names a call to fabd this client does not make: " + ask.Op)
	}
	binding, err := fabd.Bind("")
	if err != nil {
		errf("%s is read by fabd alone, and this call binds no fabd (%v); %s", ask.Key, err, nothing)
		return fabd.ExitRefused
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: ask.Op, Fields: fields}, "")
	var gone *fabd.Unreachable
	var refused *fabd.Refused
	switch {
	case errors.As(err, &gone) && set && !gone.Unsent:
		errf("no answer from fabd: %s; whether %s was written is UNKNOWN: `fab settings get %s` reads it back", gone.Msg, ask.Key, ask.Key)
		return fabd.ExitUnknown
	case errors.As(err, &gone):
		errf("no answer from fabd, which alone reads %s: %s; %s", ask.Key, gone.Msg, nothing)
		return fabd.ExitUnknown
	case errors.As(err, &refused):
		errf("fabd, which alone reads %s, REFUSED %s; %s", ask.Key, refused.Error(), nothing)
		return fabd.ExitRefused
	case err != nil:
		return classifyJobErr(err)
	}
	if set {
		was := "unset"
		if reply["was"] != nil {
			was = pyJSON(reply["was"], 0)
		}
		fmt.Printf("fab settings: %s = %s (was %s) in fabd's own settings, kept in %s\n", ask.Key, pyJSON(reply["value"], 0), was, fabd.PyStr(reply["file"]))
		if ask.Reads == "start" {
			fmt.Println("  fabd reads this key as it starts: the running one keeps its value until its next start")
		}
		return 0
	}
	file := fabd.Str(reply["file"])
	withFile := func(label string) string {
		if file != "" {
			return label + " " + file
		}
		return label
	}
	var rawDefault any
	if len(ask.Default) > 0 {
		rawDefault = ask.Default
	}
	effectiveVal := reply["value"]
	source := withFile("fabd: its policy file")
	switch {
	case reply["value"] == nil:
		if reply["in_force"] != nil {
			effectiveVal = reply["in_force"]
		} else {
			effectiveVal = rawDefault
		}
		source = "fabd holds none: the default"
	case reply["source"] == "fab settings":
		source = withFile("fabd: fab settings")
	case reply["source"] == "policy file":
		if file != "" {
			source = "fabd: policy file " + file
		} else {
			source = "fabd: its policy file"
		}
	case reply["source"] == "live" && ask.Reads == "start":
		source = withFile("fabd: set since it started, read at its next start")
	case reply["source"] == "live":
		source = withFile("fabd: set live")
	}
	if ask.JSON {
		doc := pyOrdered{
			{"key", ask.Key},
			{"value", effectiveVal},
			{"default", rawDefault},
			{"until", nil},
			{"source", source},
		}
		if file != "" {
			doc = append(doc, pyOrdered{{"file", file}}...)
		}
		fmt.Println(pyJSON(doc, 0))
		return 0
	}
	fmt.Printf("%s = %s (%s)\n", ask.Key, pyJSON(effectiveVal, 0), source)
	return 0
}
