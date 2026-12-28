package main

import (
	"errors"
	"strings"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

func submitRetrying(binding *fabd.Binding, fields map[string]any, key string) (map[string]any, error) {
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.submit", Fields: fields}, key)
	var ref *fabd.Refused
	if err == nil || !errors.As(err, &ref) || ref.Code != "UNKNOWN_FIELD" {
		return reply, err
	}
	var dropped []string
	for _, word := range strings.Split(ref.Detail, ",") {
		if (word == "attached" && fields["attached"] == true) || (word == "supersede_key" && fields["supersede_key"] != nil) ||
			(word == "lane_head" && fields["lane_head"] != nil) ||
			(word == "serves" && fields["serves"] != nil) {
			dropped = append(dropped, word)
		}
	}
	if len(dropped) == 0 {
		return reply, err
	}
	for _, word := range dropped {
		delete(fields, word)
	}
	errf("fabd refused the %s hint (an older server); submitting once without it", strings.Join(dropped, " and "))
	return fabd.CallRetrying(binding, proto.Request{Op: "job.submit", Fields: fields}, key)
}
