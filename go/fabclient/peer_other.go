//go:build !linux

package fabclient

import "net"

// No carrier runs where it could not tell who is asking.
const peerUIDReads = false

var peerUID = func(net.Conn) (int, bool) { return 0, false }
