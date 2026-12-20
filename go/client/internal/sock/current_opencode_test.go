package sock

import "testing"

// The event fleet's OpenCode plugin asks with follows its base event's live route; a spelling no adapter serves does not.
func TestLiveRouteFollowsAnOpenCodeCall(t *testing.T) {
	primarySock, nativeSock := liveRouteFixture(t)
	noLaunchEnv(t, "ds41f")
	writeRouteFile(t, primarySock, routeDoc(1, "*", []string{"hook"}, []string{"PreToolUse", "Stop"}))
	for event, want := range map[string]string{"opencode:PreToolUse": nativeSock, "opencode:Stop": primarySock} {
		if got := hookDialPath(t, primarySock, event); got != want {
			t.Fatalf("%s: dialed %q, want %q", event, got, want)
		}
	}
}
