package main

import "testing"

// fab land's words are fabd's when they name its forms or a fabd is bound, whatever --via-fabd says after them.
func TestFabLandKnowsItsFabdForms(t *testing.T) {
	none := func(string) string { return "" }
	bound := func(name string) string {
		if name == "FABD_SOCKET" {
			return "/s"
		}
		return ""
	}
	for _, c := range []struct {
		args []string
		env  func(string) string
		fabd bool
	}{
		{[]string{"status", "op"}, none, true},
		{[]string{"--tip=x"}, none, true},
		{[]string{"enter"}, none, false},
		{[]string{"enter"}, bound, true},
		{[]string{"enter", "--via-fabd"}, bound, false},
	} {
		if got := landFabd(c.args, c.env); got != c.fabd {
			t.Errorf("fab land %q: fabd %v, want %v", c.args, got, c.fabd)
		}
	}
}
