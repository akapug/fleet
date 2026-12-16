package commandhelp

import "testing"

func TestNearest(t *testing.T) {
	for _, c := range []struct {
		input      string
		candidates []string
		want       string
	}{
		{"freeze", []string{"seat freeze", "seat thaw"}, "seat freeze"},
		{"freeze", []string{"seat freeze", "freezer"}, "seat freeze"},
		{"freeze", []string{"seat freeze", "seat freeze"}, "seat freeze"},
		{"freeze", []string{"seat freeze", "job freeze"}, ""},
		{"freeze", []string{"job freeze", "seat freeze", "freezer"}, ""},
		{"freeze", []string{"seat freeze", "freeze"}, ""},
		{"freeze", []string{"freeze", "seat freeze"}, ""},
		{"freeze", []string{"seat freezer", "seat unfreeze"}, ""},
		{"raed", []string{"seat read"}, ""},
		{"freeze now", []string{"seat freeze"}, ""},
		{"seat freeze", []string{"project seat freeze"}, "project seat freeze"},
		{"raed", []string{"wait", "read", "post"}, "read"},
		{"ssetings", []string{"settings"}, "settings"},
		{"ree", []string{"red", "read"}, "red"},
		{"ree", []string{"read", "red"}, "red"},
		{"read", []string{"reed", "read"}, ""},
		{"", []string{"read"}, ""},
		{"read", nil, ""},
		{"zzzzzzzz", []string{"read"}, ""},
		{"x", []string{"read", "abc"}, ""},
		{"réad", []string{"read"}, "read"},
		{"猫犬", []string{"犬猫"}, "犬猫"},
		{"猫", []string{"馬牛"}, ""},
		{"r", []string{""}, ""},
		{string(make([]byte, 10000)), []string{"read"}, ""},
	} {
		if got := Nearest(c.input, c.candidates); got != c.want {
			t.Errorf("input %q: got %q, want %q", c.input, got, c.want)
		}
	}
}
