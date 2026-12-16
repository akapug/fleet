package main

import (
	"flag"

	"github.com/akapug/fleet/client/internal/proto"
)

// The caller selects a cursor, never the resident's key, source or purpose.
func runRecordsAttest(args []string) {
	fs := flag.NewFlagSet("records-attest", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	after := fs.Int64("after", 0, "resume after this fab audit sequence")
	through := fs.Int64("through", 0, "retain this snapshot's upper sequence")
	limit := fs.Int64("limit", 0, "requested page bound (resident policy clamps it)")
	fs.Parse(args)
	noPositional(fs, "usage: fleetc records-attest [--after N] [--through N] [--limit N] [--sock PATH] [--key-file PATH]")
	fields := map[string]any{}
	seen := setFlags(fs)
	for name, value := range map[string]int64{"after": *after, "through": *through, "limit": *limit} {
		if seen[name] {
			fields[name] = value
		}
	}
	callAndPrint(*sockPath, *keyFile, *timeoutMs, proto.Request{Op: "records.attest", Fields: fields})
}
