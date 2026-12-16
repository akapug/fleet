package fabclient

import (
	"fmt"
	"strings"
)

// SubmitFieldsClosed is the hello feature of a fabd that realizes or refuses the following asks by name
// (rust fleetd-fab server.rs SUBMIT_FIELDS_CLOSED_FEATURE): it serves `control`, `cache_results`, `rerun_since`,
// `state` and a `fab-step-plan` argv, or says it does not. gen3's fabd refused a field it did not take (UNKNOWN_FIELD);
// gen5's keeps any field unread, so these go only to a fabd naming this.
const SubmitFieldsClosed = "submit-fields-closed/1"

// closedFields are the job.submit fields only a SubmitFieldsClosed fabd is sent, each with the flag that asks it.
var closedFields = [][2]string{
	{"control", "--control"}, {"cache_results", "--cache-results"}, {"rerun_since", "--rerun-since"}, {"state", "--state"},
}

// unserved is the refusal for a job.submit request that asks what the fabd that answered ack (this connection's hello)
// would keep unread, else nil: no word of it reaches that fabd, and nothing is submitted.
func unserved(request Request, ack map[string]any) *Refused {
	if request.Op != "job.submit" {
		return nil
	}
	var asked []string
	for _, pair := range closedFields {
		if v, ok := request.Fields[pair[0]]; ok && v != nil && (pair[0] != "cache_results" || v != false) {
			asked = append(asked, pair[1])
		}
	}
	if argv, ok := request.Fields["argv"].([]string); ok && len(argv) > 0 && argv[0] == "fab-step-plan" {
		asked = append(asked, "--steps")
	}
	if len(asked) == 0 {
		return nil
	}
	if features, ok := ack["features"].([]any); ok {
		for _, feature := range features {
			if feature == SubmitFieldsClosed {
				return nil
			}
		}
	}
	return &Refused{Code: "UNSERVED", Detail: fmt.Sprintf("%s: this fabd names no %s, so it would keep the ask unread; "+
		"nothing was submitted", strings.Join(asked, " "), SubmitFieldsClosed)}
}
