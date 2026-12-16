package main

// These fabc commands have no fabd transport. Their owner is local input
// validation or fleetd's settings product, so a missing fabd must not boot gen 1.
func localFabVerb(verb string) bool {
	return verb == "fab work peek" || verb == "fab task mirror" || verb == "fab release" || verb == "fab release nightly status" || verb == "fab release nightly --install-timer" || verb == "fab release nightly run" || verb == "fab scratch evicted" || verb == "fab scratch restore" || verb == "fab scratch small" || verb == "fab scratch big" || verb == "fab scratch durable" || verb == "fab catalog" || verb == "fab settings" || verb == "fab mirror" || verb == "fab src" || verb == "fab storage-matrix"
}
