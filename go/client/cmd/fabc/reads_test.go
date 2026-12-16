package main

import (
	"reflect"
	"testing"
	"time"
)

func TestReadRequestKeepsSelectorsAtTheServer(t *testing.T) {
	req, path, key, timeout, err := readRequest("task", []string{"show", "#263", "--json", "--sock", "/owned/fleetd.sock", "--key-file", "/owned/key.json", "--timeout", "8000"})
	if err != nil {
		t.Fatal(err)
	}
	if req.Op != "task.show" || path != "/owned/fleetd.sock" || key != "/owned/key.json" || timeout != 8*time.Second {
		t.Fatalf("wrong request bindings: %#v %q %q %s", req, path, key, timeout)
	}
	if !reflect.DeepEqual(req.Fields["args"], []string{"#263", "--json"}) {
		t.Fatalf("selectors changed: %#v", req.Fields)
	}
}

func TestNativeTaskWritersPreserveArgs(t *testing.T) {
	for _, args := range [][]string{{"add", "native task", "--act", "verify", "--due", "1d"},
		{"comment", "task/1", "native evidence"},
		{"close", "task/1", "--open-children-stay", "reason", "with spaces"},
		{"observed", "task/1", "--evidence", "native check"},
		{"close", "task/1"}, // Server owns missing reason and unsupported option refusals.
		{"close", "task/1", "--by-run", "run/1", "reason"},
		{"observed", "task/1", "--evidence", "check", "--screenshot", "capture.png"},
		{"observed", "task/1", "--evidence", "check", "--page", "https://example.test"}} {
		req, _, _, _, err := readRequest("task", args)
		if err != nil {
			t.Fatal(err)
		}
		if req.Op != "task."+args[0] || !reflect.DeepEqual(req.Fields["args"], args[1:]) {
			t.Fatalf("task writer changed: %#v", req)
		}
	}
}

func TestTaskWriterSeparatorPreservesTransportShapedText(t *testing.T) {
	for _, head := range [][]string{{"comment", "task/1"}, {"close", "task/1"}, {"observed", "task/1", "--evidence", "check"}} {
		for _, flag := range []string{"--sock", "--key-file", "--timeout", "--help"} {
			for _, tail := range [][]string{{flag, "evidence"}, {flag}} {
				args := append(append([]string{}, head...), "--sock", "/owned/fleetd.sock", "--key-file", "/owned/key.json", "--timeout", "8000", "--")
				args = append(args, tail...)
				req, path, key, timeout, err := readRequest("task", args)
				if err != nil {
					t.Fatalf("%s literal %v: %v", head[0], tail, err)
				}
				want := append(append(append([]string{}, head[1:]...), "--"), tail...)
				if path != "/owned/fleetd.sock" || key != "/owned/key.json" || timeout != 8*time.Second || !reflect.DeepEqual(req.Fields["args"], want) {
					t.Fatalf("%s literal %v changed request or transport: %#v %q %q %s", head[0], tail, req, path, key, timeout)
				}
			}
		}
	}
}

func TestReadRequestCarriesEmptyArgsAsArray(t *testing.T) {
	for _, domain := range []string{"task", "work"} {
		req, _, _, _, err := readRequest(domain, []string{"list"})
		if err != nil {
			t.Fatal(err)
		}
		if !reflect.DeepEqual(req.Fields["args"], []string{}) {
			t.Fatalf("empty args not an array: %#v", req.Fields)
		}
	}
}

func TestReadRequestRejectsUnknownDomains(t *testing.T) {
	for _, domain := range []string{"", "settings", "dispatch", "arbitrary"} {
		if _, _, _, _, err := readRequest(domain, []string{"list"}); err == nil {
			t.Fatalf("accepted unknown read domain %q", domain)
		}
	}
}

func TestReadRequestRejectsUnknownVerbsAndInvalidTransportBudget(t *testing.T) {
	for _, args := range [][]string{{"assign", "task/1"}, {"unknown", "task/1"}, {"observed-typo", "task/1"}, {"show", "task/1", "--timeout", "0"}, {"show", "task/1", "--timeout", "wat"}, {"show", "task/1", "--sock"}} {
		if _, _, _, _, err := readRequest("task", args); err == nil {
			t.Fatalf("accepted invalid read: %#v", args)
		}
	}
}
