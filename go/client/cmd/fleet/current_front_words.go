package main

func frontParsesWords(verb string) bool {
	_, front := routeHandlers[verb]
	return front || frontEntrances[verb]
}
