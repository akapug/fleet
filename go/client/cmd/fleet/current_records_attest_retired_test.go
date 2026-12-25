package main

import (
	"strings"
	"testing"
)

func TestRecordsAttestIsNotOffered(t *testing.T) {
	if isDomainVerb("records-attest") || strings.Contains(clientUsage, "records-attest") {
		t.Fatal("fleetc still offers records-attest, which is retired")
	}
	if !isDomainVerb("events-tail") || !strings.Contains(clientUsage, "events-tail") {
		t.Fatal("the control: events-tail is offered")
	}
}
