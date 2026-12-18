package main

import (
	"flag"
	"reflect"
	"testing"
)

func TestDutyFlagsRideOnlyWhenSeen(t *testing.T) {
	for _, tc := range []struct {
		args []string
		want map[string]any
	}{
		{[]string{"--held-by", "compaction.fold_auto"}, map[string]any{"held_by": "compaction.fold_auto"}},
		{[]string{"--accept-loss", "seats may fill tonight"}, map[string]any{"accept_loss": "seats may fill tonight"}},
		{nil, map[string]any{}},
	} {
		fs := flag.NewFlagSet("settings-set", flag.ContinueOnError)
		heldBy, acceptLoss := dutyFlags(fs)
		if err := fs.Parse(tc.args); err != nil {
			t.Fatal(err)
		}
		fields := map[string]any{}
		dutyFields(setFlags(fs), fields, *heldBy, *acceptLoss)
		if !reflect.DeepEqual(fields, tc.want) {
			t.Fatalf("%v: fields %v, want %v", tc.args, fields, tc.want)
		}
	}
}
