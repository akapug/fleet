package main

import (
	"bytes"
	"io"
	"os"
	"strings"
	"testing"
)

// nativeRouteCapture runs fn with stdout and stderr captured.
func nativeRouteCapture(t *testing.T, fn func() routeOutcome) (routeOutcome, string, string) {
	t.Helper()
	oldOut, oldErr := os.Stdout, os.Stderr
	ro, wo, _ := os.Pipe()
	re, we, _ := os.Pipe()
	os.Stdout, os.Stderr = wo, we
	var out, errw bytes.Buffer
	done := make(chan struct{}, 2)
	go func() { io.Copy(&out, ro); done <- struct{}{} }()
	go func() { io.Copy(&errw, re); done <- struct{}{} }()
	got := fn()
	wo.Close()
	we.Close()
	<-done
	<-done
	os.Stdout, os.Stderr = oldOut, oldErr
	return got, out.String(), errw.String()
}

func TestNoRouteHandlerExecsAReleaseScript(t *testing.T) {
	for _, verb := range []string{"fab land", "fab train", "fleet land", "fleet fire", "fleet memory check", "fab work install-guard", "fab work clone"} {
		if routeHandlers[verb] == nil {
			t.Errorf("%s has no native handler", verb)
		}
	}
	for _, verb := range []string{"fleet plainland", "fab landmerge", "fleet toy witness", "fab ci trunk"} {
		if routeHandlers[verb] != nil {
			t.Errorf("%s still has a handler; it is retired by its routes.json row", verb)
		}
	}
}

func TestTestSplitIsRetiredByName(t *testing.T) {
	got, _, errw := nativeRouteCapture(t, func() routeOutcome { return serveTestSplit([]string{"tests/x.py"}, routeCall{verb: "fab test split"}) })
	if got.exit != 2 || !strings.HasPrefix(errw, "fab test split: retired; ") || !strings.Contains(errw, "cargo-test-par") {
		t.Fatalf("%+v %s", got, errw)
	}
	got, out, _ := nativeRouteCapture(t, func() routeOutcome { return serveTestSplit([]string{"--help"}, routeCall{verb: "fab test split"}) })
	if got.exit != 0 || !strings.HasPrefix(out, "fab test split: retired; ") {
		t.Fatalf("help: %+v %s", got, out)
	}
}

func TestLandFormsWithNoCurrentPathRefuseByName(t *testing.T) {
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	for _, c := range []struct {
		handler func([]string, routeCall) routeOutcome
		verb    string
		args    []string
	}{
		{serveLandService, "fleet land", []string{"--fix"}},
		{serveLandService, "fleet land", []string{"--via-fabd", "--apply"}},
	} {
		got, _, errw := nativeRouteCapture(t, func() routeOutcome { return c.handler(c.args, routeCall{verb: c.verb}) })
		if !got.served || got.exit != 2 || !strings.Contains(errw, "REFUSED, nothing ran: this land form is not served here") {
			t.Errorf("%s %v: %+v %s", c.verb, c.args, got, errw)
		}
	}
	for _, args := range [][]string{{"--tip", "abc"}, {"--ref", "HEAD"}, {"status", "op1"}, {"resume", "op1", "--key", "k1"}, {"log"}} {
		got, _, errw := nativeRouteCapture(t, func() routeOutcome { return serveFabLand(args, routeCall{verb: "fab land"}) })
		if !got.served || got.exit != 2 || strings.TrimSpace(errw) != "gone: use fleet land enter" {
			t.Errorf("fab land %v: %+v %q", args, got, errw)
		}
	}
}

func TestTrainLandsAsFleetLandAndRefusesTheReadLedger(t *testing.T) {
	got, out, _ := nativeRouteCapture(t, func() routeOutcome { return serveTrain(nil, routeCall{verb: "fab train"}) })
	if got.exit != 0 || !strings.Contains(out, "usage: fab train land") {
		t.Fatalf("bare: %+v %s", got, out)
	}
	for _, word := range []string{"read", "status", "queue"} {
		got, _, errw := nativeRouteCapture(t, func() routeOutcome {
			return serveTrain([]string{word, "abc123"}, routeCall{verb: "fab train"})
		})
		if got.exit != 2 || !strings.Contains(errw, "fab train "+word+": REFUSED") || !strings.Contains(errw, "no land read ledger") {
			t.Errorf("%s: %+v %s", word, got, errw)
		}
	}
	// land is fleet land: a form the service does not take refuses in fleet land's words.
	got, _, errw := nativeRouteCapture(t, func() routeOutcome {
		return serveTrain([]string{"land", "--past-jam", "r"}, routeCall{verb: "fab train"})
	})
	if got.exit != 2 || !strings.Contains(errw, "fleet land --past-jam r: REFUSED") {
		t.Fatalf("train land: %+v %s", got, errw)
	}
}

func TestFireServesListAndStopsAndRefusesEveryOtherWord(t *testing.T) {
	for _, args := range [][]string{nil, {"start", "x"}, {"why", "x"}} {
		got, _, errw := nativeRouteCapture(t, func() routeOutcome { return serveFire(args, routeCall{verb: "fleet fire"}) })
		if !got.served || got.exit != 2 || !strings.Contains(errw, "fleet serves only fleet fire list") {
			t.Errorf("%v: %+v %s", args, got, errw)
		}
	}
	for _, args := range [][]string{{"--help"}, {"stop", "--help"}, {"lift", "-h"}, {"stops", "--help"}} {
		helped, usage, _ := nativeRouteCapture(t, func() routeOutcome { return serveFire(args, routeCall{verb: "fleet fire"}) })
		if helped.exit != 0 || !strings.Contains(usage, "usage: fleet fire list") || !strings.Contains(usage, "fleet fire lift STOP --by NAME") {
			t.Fatalf("%v: %+v %s", args, helped, usage)
		}
	}
	// A stop word is the front's: with no front to ask it fails as itself, never as a word nobody serves.
	t.Setenv("FLEETD_SOCK", t.TempDir()+"/none.sock")
	for _, args := range [][]string{{"stops"}, {"stop", "x"}, {"lift", "s1", "--by", "pat"}} {
		got, _, errw := nativeRouteCapture(t, func() routeOutcome { return serveFire(args, routeCall{verb: "fleet fire"}) })
		if got.exit != 2 || strings.Contains(errw, "REFUSED") || !strings.Contains(errw, "fleet fire "+args[0]+":") {
			t.Errorf("%v: %+v %s", args, got, errw)
		}
	}
	got, out, _ := nativeRouteCapture(t, func() routeOutcome { return serveFire([]string{"list", "--help"}, routeCall{verb: "fleet fire"}) })
	if got.exit != 0 || !strings.Contains(out, "usage: fleet fire list") {
		t.Fatalf("list help: %+v %s", got, out)
	}
}
