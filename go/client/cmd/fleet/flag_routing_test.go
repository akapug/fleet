package main

import (
	"os"
	"path/filepath"
	"testing"
)

func TestFlagParityRoutingToFabClient(t *testing.T) {
	tree := t.TempDir()
	binDir := filepath.Join(tree, "bin")
	if err := os.MkdirAll(binDir, 0o755); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"fabclient", "fabc-client"} {
		if err := os.WriteFile(filepath.Join(binDir, name), []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	noEnv := func(string) string { return "" }
	for _, c := range []struct {
		line []string
		want string
	}{
		{[]string{"test", "--booking", "b1700-load", "--input", "/tmp/in", "--hub-port", "8080", "--", "true"}, "fabclient"},
		{[]string{"test", "--booking=b1700-load", "--input=/tmp/in", "--", "true"}, "fabclient"},
		{[]string{"test", "--booking", "b1700-load", "--hub-port=8080", "--", "true"}, "fabclient"},
		{[]string{"test", "--work-kind", "fast", "--", "true"}, "fabclient"},
		{[]string{"test", "--work-kind=fast", "--", "true"}, "fabclient"},
		{[]string{"status", "--window-min", "30"}, "fabc-client"},
		{[]string{"status", "--until", "1h"}, "fabc-client"},
		{[]string{"job", "list"}, "fabclient"},
		{[]string{"job", "list", "--limit", "2"}, "fabclient"},
		{[]string{"job", "list", "--limit", "2", "--before", "41"}, "fabclient"},
		{[]string{"job", "list", "--failed"}, "fabclient"},
		{[]string{"job", "list", "--failed", "--json"}, "fabclient"},
		{[]string{"job", "list", "--json"}, "fabclient"},
		{[]string{"test", "--booking", "b1700-load", "--", "true"}, "fabc-client"},
		{[]string{"kill", "job_0123456789abcdef01234567"}, "fabc-client"},
		{[]string{"kill", "--reason", "stale duplicate", "job_0123456789abcdef01234567"}, "fabc-client"},
		{[]string{"job", "cancel", "job_0123456789abcdef01234567"}, "fabc-client"},
		{[]string{"job", "cancel", "--reason", "stale duplicate", "job_0123456789abcdef01234567"}, "fabc-client"},
	} {
		bin, why := computeCompiled(tree, c.line, noEnv)
		if filepath.Base(bin) != c.want {
			t.Fatalf("fab %v: routed to %q (why=%q), want %q", c.line, bin, why, c.want)
		}
	}
}
