package main

// frontParsesWords is true for a verb whose words this client sends to the front's own parser (a routeHandlers entry,
// served over the front's socket): the front answers an unknown or new sub-word itself, so this client never refuses
// one from its bundled help cache.
func frontParsesWords(verb string) bool {
	_, front := routeHandlers[verb]
	return front || frontEntrances[verb]
}
