package sock

// THE LIVE NATIVE ROUTE (task: native-route-live). A running caller reads the native route from the file fleetd
// publishes beside its socket (<run>/native-route.json, fleetd/seats/nativeroute.py), never from env rendered at launch:
// a flip or a rollback is one setting, effective on the next call, with no relaunch. A missing, unreadable or garbled
// file routes to the primary (Python) socket, and a valid file wins over any launch env.

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func writeRouteFile(t testing.TB, primarySock string, doc any) {
	t.Helper()
	var data []byte
	if raw, ok := doc.(string); ok {
		data = []byte(raw)
	} else {
		var err error
		if data, err = json.Marshal(doc); err != nil {
			t.Fatalf("marshal route: %v", err)
		}
	}
	dir := filepath.Dir(primarySock)
	tmp := filepath.Join(dir, ".native-route.json.tmp")
	if err := os.WriteFile(tmp, data, 0o600); err != nil {
		t.Fatalf("write route: %v", err)
	}
	if err := os.Rename(tmp, filepath.Join(dir, "native-route.json")); err != nil {
		t.Fatalf("rename route: %v", err)
	}
}

func routeDoc(gen int, pilots any, ops, events []string) map[string]any {
	return map[string]any{"format": "fleet-native-route/1", "generation": gen, "pilots": pilots, "ops": ops, "events": events}
}

// setRouteWords is what t.Setenv(FLEET_NATIVE_OPS|FLEET_NATIVE_HOOK_EVENTS, csv) was before the route went live: it
// republishes the route file beside primarySock with `field` ("ops" or "events") set to csv's words, every seat a
// pilot, and names this caller a seat.
var routeWords = map[string]map[string][]string{}
var routeGeneration int

func setRouteWords(t *testing.T, primarySock, field, csv string) {
	t.Helper()
	t.Setenv(EnvSeatName, "test-seat")
	dir := filepath.Dir(primarySock)
	words := routeWords[dir]
	if words == nil {
		words = map[string][]string{"ops": {}, "events": {}}
		routeWords[dir] = words
		t.Cleanup(func() { delete(routeWords, dir) })
	}
	list := []string{}
	for _, w := range strings.Split(csv, ",") {
		if w = strings.TrimSpace(w); w != "" {
			list = append(list, w)
		}
	}
	words[field] = list
	routeGeneration++
	writeRouteFile(t, primarySock, routeDoc(routeGeneration, "*", words["ops"], words["events"]))
}

// launchEnv is what env-at-launch rendered for a native pilot (fleetd/seats/harnesses.py _native_env before this change).
func launchEnv(t *testing.T, nativeSock string) {
	t.Helper()
	t.Setenv("FLEET_CHAT_NAME", "ds41f")
	t.Setenv("FLEET_NATIVE_SOCK", nativeSock)
	t.Setenv("FLEET_NATIVE_OPS", "hook,session.whoami")
	t.Setenv("FLEET_NATIVE_HOOK_EVENTS", "PreToolUse,Stop")
}

func noLaunchEnv(t *testing.T, seat string) {
	t.Helper()
	t.Setenv("FLEET_CHAT_NAME", seat)
	t.Setenv("FLEET_NATIVE_SOCK", "")
	t.Setenv("FLEET_NATIVE_OPS", "")
	t.Setenv("FLEET_NATIVE_HOOK_EVENTS", "")
}

func hookDialPath(t *testing.T, primarySock, event string) string {
	t.Helper()
	c, _, _, err := DialWaitForHook(primarySock, event, 2*time.Second, 2*time.Second, 10*time.Millisecond, func() bool { return false })
	if err != nil {
		t.Fatalf("DialWaitForHook(%s): %v", event, err)
	}
	defer c.Close()
	return c.Path()
}

func liveRouteFixture(t *testing.T) (primarySock, nativeSock string) {
	t.Helper()
	dir := shortTempDir(t)
	primarySock = filepath.Join(dir, "fleetd-seat.sock")
	nativeSock = filepath.Join(dir, "fleetd-native.sock")
	_, stopPrimary := startMockServer(t, primarySock, "primary", "")
	t.Cleanup(stopPrimary)
	_, stopNative := startMockServer(t, nativeSock, "native", "")
	t.Cleanup(stopNative)
	return primarySock, nativeSock
}

func TestLiveRouteFlipAndRollbackWithoutRelaunch(t *testing.T) {
	primarySock, nativeSock := liveRouteFixture(t)
	// A seat launched with NO native env: the route reaches it only through the published file.
	noLaunchEnv(t, "ds41f")
	if got := hookDialPath(t, primarySock, "PreToolUse"); got != primarySock {
		t.Fatalf("no route file: dialed %q, want primary %q", got, primarySock)
	}
	steps := []struct {
		name   string
		doc    map[string]any
		event  string
		native bool
	}{
		{"flip every seat", routeDoc(1, "*", []string{"hook"}, []string{"PreToolUse"}), "PreToolUse", true},
		{"unlisted event stays primary", routeDoc(1, "*", []string{"hook"}, []string{"PreToolUse"}), "Stop", false},
		{"rollback: no pilots", routeDoc(2, []string{}, []string{"hook"}, []string{"PreToolUse"}), "PreToolUse", false},
		{"flip one named seat", routeDoc(3, []string{"ds41f"}, []string{"hook.policy"}, []string{"PreToolUse"}), "PreToolUse", true},
		{"another seat named only", routeDoc(4, []string{"k31"}, []string{"hook"}, []string{"PreToolUse"}), "PreToolUse", false},
		{"rollback: no ops", routeDoc(5, "*", []string{}, []string{"PreToolUse"}), "PreToolUse", false},
		{"flip again", routeDoc(6, "*", []string{"hook"}, []string{"PreToolUse", "Stop"}), "Stop", true},
	}
	for _, step := range steps {
		writeRouteFile(t, primarySock, step.doc)
		want := primarySock
		if step.native {
			want = nativeSock
		}
		if got := hookDialPath(t, primarySock, step.event); got != want {
			t.Fatalf("%s: dialed %q, want %q", step.name, got, want)
		}
	}
}

// A vendor CLI's hook line names its event in the adapter's spelling (agy:Stop,
// devin:Stop, Cursor's stop); the route lists the fleet event the adapter serves
// it as. The route check maps the spelling to its base event, so a routed base
// routes the vendor's call; an unknown spelling stays on its own words.
func TestLiveRouteVendorSpellingsFollowTheBaseEvent(t *testing.T) {
	primarySock, nativeSock := liveRouteFixture(t)
	noLaunchEnv(t, "ds41f")
	writeRouteFile(t, primarySock, routeDoc(1, "*", []string{"hook"}, []string{"PreToolUse", "Stop", "UserPromptSubmit"}))
	for _, event := range []string{
		"agy:PreToolUse", "agy:Stop",
		"devin:PreToolUse", "devin:Stop", "devin:UserPromptSubmit",
		"preToolUse", "stop", "beforeSubmitPrompt",
	} {
		if got := hookDialPath(t, primarySock, event); got != nativeSock {
			t.Fatalf("%s: dialed %q, want native %q (its base event is routed)", event, got, nativeSock)
		}
	}
	// The same spellings stay primary while their base event is not routed.
	writeRouteFile(t, primarySock, routeDoc(2, "*", []string{"hook"}, []string{"SessionStart"}))
	for _, event := range []string{"agy:Stop", "devin:Stop", "stop", "preToolUse"} {
		if got := hookDialPath(t, primarySock, event); got != primarySock {
			t.Fatalf("%s with its base unrouted: dialed %q, want primary %q", event, got, primarySock)
		}
	}
}

func TestLiveRouteUnknownVendorSpellingStaysPrimary(t *testing.T) {
	primarySock, _ := liveRouteFixture(t)
	noLaunchEnv(t, "ds41f")
	// Every fleet event routed: a spelling no adapter serves still cannot borrow one.
	writeRouteFile(t, primarySock, routeDoc(1, "*", []string{"hook"}, []string{
		"UserPromptSubmit", "PreToolUse", "PostToolUse", "PostToolUseFailure", "Stop", "StopFailure",
		"SessionStart", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact", "SessionEnd",
	}))
	for _, event := range []string{
		"agy:PreInvocation", // agy decides this one's fleet event per call: it is never a route base
		"agy:MadeUp", "devin:MadeUp", "cursor:Stop", "vendor:Stop", "agy:", ":Stop",
	} {
		if got := hookDialPath(t, primarySock, event); got != primarySock {
			t.Fatalf("%s: dialed %q, want primary %q (unknown spelling must not route native)", event, got, primarySock)
		}
	}
}

func TestLiveRouteOpsFollowTheFile(t *testing.T) {
	primarySock, nativeSock := liveRouteFixture(t)
	noLaunchEnv(t, "ds41f")
	writeRouteFile(t, primarySock, routeDoc(1, "*", []string{"session.whoami"}, []string{}))
	c, err := DialForOp(primarySock, "session.whoami", 2*time.Second)
	if err != nil {
		t.Fatalf("DialForOp: %v", err)
	}
	c.Close()
	if c.Path() != nativeSock || !c.IsNative() {
		t.Fatalf("session.whoami dialed %q native=%v, want native %q", c.Path(), c.IsNative(), nativeSock)
	}
	writeRouteFile(t, primarySock, routeDoc(2, "*", []string{"hook"}, []string{}))
	if got := ResolveNative(primarySock, "session.whoami"); got != "" {
		t.Fatalf("op dropped from the route still resolves native %q", got)
	}
}

func TestLiveRouteMissingOrBadFileRoutesPython(t *testing.T) {
	primarySock, nativeSock := liveRouteFixture(t)
	// The worst case: a caller launched WITH native env (ds41f tonight). No valid file means Python, whatever env says.
	launchEnv(t, nativeSock)
	routePath := filepath.Join(filepath.Dir(primarySock), "native-route.json")
	bad := map[string]any{
		"missing":          nil,
		"empty":            "",
		"not json":         "{not json",
		"array":            "[]",
		"wrong format":     map[string]any{"format": "fleet-native-route/0", "generation": 1, "pilots": "*", "ops": []string{"hook"}, "events": []string{"PreToolUse"}},
		"no format":        map[string]any{"generation": 1, "pilots": "*", "ops": []string{"hook"}, "events": []string{"PreToolUse"}},
		"generation zero":  routeDoc(0, "*", []string{"hook"}, []string{"PreToolUse"}),
		"generation text":  map[string]any{"format": "fleet-native-route/1", "generation": "1", "pilots": "*", "ops": []string{"hook"}, "events": []string{"PreToolUse"}},
		"ops not a list":   map[string]any{"format": "fleet-native-route/1", "generation": 1, "pilots": "*", "ops": "hook", "events": []string{"PreToolUse"}},
		"ops missing":      map[string]any{"format": "fleet-native-route/1", "generation": 1, "pilots": "*", "events": []string{"PreToolUse"}},
		"pilots a number":  map[string]any{"format": "fleet-native-route/1", "generation": 1, "pilots": 7, "ops": []string{"hook"}, "events": []string{"PreToolUse"}},
		"pilots a word":    map[string]any{"format": "fleet-native-route/1", "generation": 1, "pilots": "ds41f", "ops": []string{"hook"}, "events": []string{"PreToolUse"}},
		"events not words": map[string]any{"format": "fleet-native-route/1", "generation": 1, "pilots": "*", "ops": []string{"hook"}, "events": []int{1}},
		"trailing brace":   `{"format":"fleet-native-route/1","generation":1,"pilots":"*","ops":["hook"],"events":["PreToolUse"]}}`,
		"trailing value":   `{"format":"fleet-native-route/1","generation":1,"pilots":"*","ops":["hook"],"events":["PreToolUse"]} {}`,
		"unknown field":    map[string]any{"format": "fleet-native-route/1", "generation": 1, "pilots": "*", "ops": []string{"hook"}, "events": []string{"PreToolUse"}, "sock": "/x"},
	}
	for name, doc := range bad {
		os.Remove(routePath)
		if doc != nil {
			writeRouteFile(t, primarySock, doc)
		}
		if got := ResolveNativeHook(primarySock, "PreToolUse"); got != "" {
			t.Fatalf("%s: hook resolves native %q, want the primary route", name, got)
		}
		if got := ResolveNative(primarySock, "session.whoami"); got != "" {
			t.Fatalf("%s: op resolves native %q, want the primary route", name, got)
		}
		if got := hookDialPath(t, primarySock, "PreToolUse"); got != primarySock {
			t.Fatalf("%s: dialed %q, want primary %q", name, got, primarySock)
		}
	}
	// A directory where the file should be is unreadable too.
	os.Remove(routePath)
	if err := os.Mkdir(routePath, 0o700); err != nil {
		t.Fatal(err)
	}
	if got := ResolveNativeHook(primarySock, "PreToolUse"); got != "" {
		t.Fatalf("directory route: resolves native %q", got)
	}
}

func TestLiveRouteTurnsOffAnEnvLaunchedCaller(t *testing.T) {
	primarySock, nativeSock := liveRouteFixture(t)
	launchEnv(t, nativeSock)
	writeRouteFile(t, primarySock, routeDoc(1, []string{}, []string{}, []string{}))
	if got := hookDialPath(t, primarySock, "PreToolUse"); got != primarySock {
		t.Fatalf("off route: env-launched caller dialed %q, want primary %q", got, primarySock)
	}
	writeRouteFile(t, primarySock, routeDoc(2, []string{"someone-else"}, []string{"hook"}, []string{"PreToolUse"}))
	if got := hookDialPath(t, primarySock, "PreToolUse"); got != primarySock {
		t.Fatalf("not a pilot: env-launched caller dialed %q, want primary %q", got, primarySock)
	}
	writeRouteFile(t, primarySock, routeDoc(3, "*", []string{"hook"}, []string{"Stop"}))
	if got := hookDialPath(t, primarySock, "PreToolUse"); got != primarySock {
		t.Fatalf("event off in the file but on in env: dialed %q, want primary %q", got, primarySock)
	}
}

// The per-call cost of the live route: cold is what a fresh fleetc process pays (stat, read, decode), warm what a long-lived
// caller pays once the file is cached (one stat).
func benchRoute(b *testing.B, cold bool) {
	dir := b.TempDir()
	primarySock := filepath.Join(dir, "fleetd-seat.sock")
	writeRouteFile(b, primarySock, routeDoc(1, "*", []string{"hook"}, []string{"PreToolUse", "Stop"}))
	b.Setenv(EnvSeatName, "ds41f")
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		if cold {
			routeCache.Lock()
			routeCache.info = nil
			routeCache.Unlock()
		}
		if ResolveNativeHook(primarySock, "PreToolUse") == "" {
			b.Fatal("route did not resolve")
		}
	}
}

func BenchmarkLiveRouteCold(b *testing.B) { benchRoute(b, true) }
func BenchmarkLiveRouteWarm(b *testing.B) { benchRoute(b, false) }

// WRITE FAMILIES (fleetd.rust_write_families, the optional "write" key). A listed family's ops go to fleetd-rs from every
// caller, pilot or not, since one family has one writer; an unlisted family, a missing or garbled file, and a transport verb
// stay on the primary (Python) socket, so no state of the file leaves a write with no writer.
func TestWriteFamiliesRouteEveryCallerAndEveryBrokenFileKeepsPython(t *testing.T) {
	dir := shortTempDir(t)
	primary := filepath.Join(dir, "fleetd-seat.sock")
	native := filepath.Join(dir, "fleetd-native.sock")
	noLaunchEnv(t, "")
	if got := ResolveNative(primary, "chat.post"); got != "" {
		t.Fatalf("no route file: chat.post resolved %q, want the primary socket", got)
	}
	flipped := routeDoc(1, []string{}, []string{}, []string{})
	flipped["write"] = []string{"chat.post", "identity"}
	writeRouteFile(t, primary, flipped)
	for op, want := range map[string]string{
		"chat.post": native, "identity.enroll": native, "identity": native,
		"chat.ack": "", "chat.post_prepare": "", "identityx.add": "", "session.whoami": "", "hook": "", "ping": "",
	} {
		if got := ResolveNative(primary, op); got != want {
			t.Errorf("write [chat.post identity], seatless caller: %s resolved %q, want %q", op, got, want)
		}
	}
	// The read route is untouched by the write key: a pilot's whoami still goes native, a non-pilot's does not.
	reads := routeDoc(2, []string{"ds41f"}, []string{"session.whoami"}, []string{})
	reads["write"] = []string{"chat.post"}
	writeRouteFile(t, primary, reads)
	t.Setenv(EnvSeatName, "ds41f")
	if got := ResolveNative(primary, "session.whoami"); got != native {
		t.Errorf("pilot whoami with a write key resolved %q, want native", got)
	}
	t.Setenv(EnvSeatName, "k31")
	if got := ResolveNative(primary, "chat.post"); got != native {
		t.Errorf("a non-pilot's chat.post resolved %q, want native (writes are not pilot-scoped)", got)
	}
	for name, doc := range map[string]any{
		"rolled back":  routeDoc(3, "*", []string{}, []string{}),
		"garbled":      `{"format":"fleet-native-route/1","generation":4,"pilots":"*","ops":[],"events":[],"write":["chat.post"]}}`,
		"write a word": map[string]any{"format": "fleet-native-route/1", "generation": 5, "pilots": "*", "ops": []string{}, "events": []string{}, "write": "chat.post"},
		"unknown key":  map[string]any{"format": "fleet-native-route/1", "generation": 6, "pilots": "*", "ops": []string{}, "events": []string{}, "write": []string{"chat.post"}, "writers": 1},
		"no events":    map[string]any{"format": "fleet-native-route/1", "generation": 7, "pilots": "*", "ops": []string{}, "write": []string{"chat.post"}},
		"wrong format": map[string]any{"format": "fleet-native-route/2", "generation": 8, "pilots": "*", "ops": []string{}, "events": []string{}, "write": []string{"chat.post"}},
	} {
		writeRouteFile(t, primary, doc)
		if got := ResolveNative(primary, "chat.post"); got != "" {
			t.Errorf("%s file: chat.post resolved %q, want the primary socket", name, got)
		}
	}
	if err := os.Remove(filepath.Join(dir, NativeRouteFile)); err != nil {
		t.Fatal(err)
	}
	if got := ResolveNative(primary, "chat.post"); got != "" {
		t.Errorf("deleted file: chat.post resolved %q, want the primary socket", got)
	}
}

func TestPhase2NativeReadOpsRouteWhenListedAndWritesStillRefused(t *testing.T) {
	dir := t.TempDir()
	primary := filepath.Join(dir, "fleetd.sock")
	native := filepath.Join(dir, "fleetd-native.sock")
	if err := os.WriteFile(native, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv(EnvSeatName, "gemini-agy")
	t.Setenv("FLEET_NATIVE_OPS", "")
	t.Setenv("FLEET_NATIVE_SOCK", "")

	readOps := []string{
		"session.whoami",
		"chat.read",
		"chat.rooms",
		"chat.verify",
		"chat.search",
		"task.priorities",
		"task.history",
	}
	writeOps := []string{
		"chat.post",
		"chat.ack",
		"task.update",
		"task.close",
		"events.append",
	}
	allOps := append(append([]string{}, readOps...), writeOps...)
	writeRouteFile(t, primary, routeDoc(1, "*", allOps, []string{}))
	for _, op := range readOps {
		if got := ResolveNative(primary, op); got != native {
			t.Errorf("listed read op %s resolved %q, want native %q", op, got, native)
		}
	}
	for _, op := range writeOps {
		if got := ResolveNative(primary, op); got != "" {
			t.Errorf("write op %s routed via read ops to %q, want primary", op, got)
		}
	}
	// Removing an op from route.ops immediately rolls it back to primary.
	writeRouteFile(t, primary, routeDoc(2, "*", []string{"hook"}, []string{}))
	for _, op := range readOps {
		if got := ResolveNative(primary, op); got != "" {
			t.Errorf("unlisted read op %s resolved %q, want primary", op, got)
		}
	}
}

func TestOpsPilotsRoutesOnlyNamedSeatAndKeepsNonPilotOnPython(t *testing.T) {
	primary, native := liveRouteFixture(t)
	canary := "fleet-rebuild-morph-ultra-ds41f"
	other := "gemini-agy"

	// Fleet-wide pilots is "*" for hook + chat.read, while chat.rooms is piloted ONLY for ds41f.
	doc := routeDoc(1, "*", []string{"hook", "chat.read"}, []string{"Stop"})
	doc["ops_pilots"] = map[string][]string{"chat.rooms": {canary}}
	writeRouteFile(t, primary, doc)

	noLaunchEnv(t, canary)
	if got := ResolveNative(primary, "chat.rooms"); got != native {
		t.Fatalf("pilot seat chat.rooms resolved %q, want native %q", got, native)
	}
	cPilot, err := DialForOp(primary, "chat.rooms", 2*time.Second)
	if err != nil {
		t.Fatalf("pilot DialForOp(chat.rooms): %v", err)
	}
	if cPilot.Path() != native {
		cPilot.Close()
		t.Fatalf("pilot seat dialed %q, want native %q", cPilot.Path(), native)
	}
	cPilot.Close()

	// Non-pilot seat's chat.rooms MUST still dial Python (primary) even though pilots == "*".
	noLaunchEnv(t, other)
	if got := ResolveNative(primary, "chat.rooms"); got != "" {
		t.Fatalf("non-pilot seat chat.rooms resolved %q, want primary", got)
	}
	cOther, err := DialForOp(primary, "chat.rooms", 2*time.Second)
	if err != nil {
		t.Fatalf("non-pilot DialForOp(chat.rooms): %v", err)
	}
	if cOther.Path() != primary {
		cOther.Close()
		t.Fatalf("non-pilot seat dialed %q, want primary %q", cOther.Path(), primary)
	}
	cOther.Close()
	// Non-pilot seat still gets fleet-wide chat.read natively.
	if got := ResolveNative(primary, "chat.read"); got != native {
		t.Fatalf("non-pilot seat chat.read resolved %q, want native %q", got, native)
	}

	// Even if chat.rooms is also listed in top-level ops, ops_pilots still restricts it to the named pilot.
	doc2 := routeDoc(2, "*", []string{"hook", "chat.read", "chat.rooms"}, []string{"Stop"})
	doc2["ops_pilots"] = map[string][]string{"chat.rooms": {canary}}
	writeRouteFile(t, primary, doc2)
	noLaunchEnv(t, other)
	if got := ResolveNative(primary, "chat.rooms"); got != "" {
		t.Fatalf("non-pilot seat chat.rooms with ops+ops_pilots resolved %q, want primary", got)
	}
	noLaunchEnv(t, canary)
	if got := ResolveNative(primary, "chat.rooms"); got != native {
		t.Fatalf("pilot seat chat.rooms with ops+ops_pilots resolved %q, want native", got)
	}

	// Write op and long-poll op in ops_pilots are blocked by generated phase1NativeReadOps.
	doc3 := routeDoc(3, "*", []string{"hook"}, []string{})
	doc3["ops_pilots"] = map[string][]string{"chat.post": {canary}, "chat.wait": {canary}}
	writeRouteFile(t, primary, doc3)
	if got := ResolveNative(primary, "chat.post"); got != "" {
		t.Fatalf("write op in ops_pilots resolved %q, want primary", got)
	}
	if got := ResolveNative(primary, "chat.wait"); got != "" {
		t.Fatalf("long-poll op in ops_pilots resolved %q, want primary", got)
	}

	// Malformed ops_pilots fails closed (routes to primary).
	for name, bad := range map[string]any{
		"not a map":    map[string]any{"format": "fleet-native-route/1", "generation": 4, "pilots": "*", "ops": []string{"chat.read"}, "events": []string{}, "ops_pilots": []string{canary}},
		"null seats":   `{"format":"fleet-native-route/1","generation":5,"pilots":"*","ops":["chat.read"],"events":[],"ops_pilots":{"chat.wait":null}}`,
		"empty op key": map[string]any{"format": "fleet-native-route/1", "generation": 6, "pilots": "*", "ops": []string{"chat.read"}, "events": []string{}, "ops_pilots": map[string][]string{"": {canary}}},
	} {
		writeRouteFile(t, primary, bad)
		if got := ResolveNative(primary, "chat.read"); got != "" {
			t.Errorf("%s: chat.read resolved %q, want primary (fail closed)", name, got)
		}
	}
}
