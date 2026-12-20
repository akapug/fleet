//go:build !linux

package main

import "errors"

func rungWaitPeerCred(int) (*rungWaitPeer, error) {
	return nil, errors.New("rung wait peer credentials require linux")
}
