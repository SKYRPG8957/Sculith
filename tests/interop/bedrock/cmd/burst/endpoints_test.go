package main

import (
	"bytes"
	"context"
	"net"
	"testing"

	"github.com/df-mc/go-nethernet"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func TestBurstKeepsLoopbackAddressesAndTransport(t *testing.T) {
	raw := &nethernet.Conn{}
	here := &net.UDPAddr{IP: net.IPv4(127, 0, 0, 2), Port: 49000}
	there := &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: 19132}
	c := &burstConn{Conn: raw, local: here, remote: there}
	// A zero-value raw connection has no ICE gatherer to query again.
	var conn net.Conn = c
	caps, ok := conn.(packet.TransportCapabilities)
	if !ok || !bytes.Equal(caps.BatchHeader(), raw.BatchHeader()) || caps.DisableEncryption() != raw.DisableEncryption() {
		t.Fatal("transport behavior changed")
	}
	for range 3 {
		if conn.LocalAddr() != here || conn.RemoteAddr() != there {
			t.Fatal("endpoint snapshot changed")
		}
	}
}

func TestBurstPreservesDialResult(t *testing.T) {
	if c, err := snapshotEndpoints(nil, context.Canceled); c != nil || err != context.Canceled {
		t.Fatalf("dial error changed: %v %v", c, err)
	}
	a, b := net.Pipe()
	defer a.Close()
	defer b.Close()
	if c, err := snapshotEndpoints(a, nil); c != a || err != nil {
		t.Fatal("unexpected transport was replaced")
	}
}
