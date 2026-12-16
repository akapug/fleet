package procs

import "testing"

func TestCap(t *testing.T) {
	for _, c := range []struct {
		env  map[string]string
		want int
	}{
		{map[string]string{}, Default},
		{map[string]string{Env: "4"}, 4},
		{map[string]string{Env: "0"}, 0},
		{map[string]string{Env: "x"}, Default},
		{map[string]string{Env: "-1"}, Default},
		{map[string]string{"GOMAXPROCS": "8", Env: "2"}, 0},
	} {
		if got := Cap(func(k string) string { return c.env[k] }); got != c.want {
			t.Errorf("Cap(%v) = %d, want %d", c.env, got, c.want)
		}
	}
}
