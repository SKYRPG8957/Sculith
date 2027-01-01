package main

import (
	"context"
	"crypto/ecdsa"
	"net"

	"github.com/df-mc/go-nethernet"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// The roster observer receives the local and remote address for every
// frame. On a fixed loopback connection those lookups would repeatedly
// enumerate ICE candidates. Keep the original connection for all I/O.
type burstNetwork struct{ minecraft.NetherNet }

func (n burstNetwork) DialContext(ctx context.Context, address string) (net.Conn, error) {
	return snapshotEndpoints(n.NetherNet.DialContext(ctx, address))
}

func (n burstNetwork) DialContextIdentity(ctx context.Context, address, token string, key *ecdsa.PrivateKey) (net.Conn, error) {
	return snapshotEndpoints(n.NetherNet.DialContextIdentity(ctx, address, token, key))
}

type burstConn struct {
	*nethernet.Conn
	local, remote net.Addr
}

var _ packet.TransportCapabilities = (*burstConn)(nil)

func snapshotEndpoints(c net.Conn, err error) (net.Conn, error) {
	raw, ok := c.(*nethernet.Conn)
	if err != nil || !ok || raw == nil {
		return c, err
	}
	return &burstConn{Conn: raw, local: raw.LocalAddr(), remote: raw.RemoteAddr()}, nil
}

func (c *burstConn) LocalAddr() net.Addr  { return c.local }
func (c *burstConn) RemoteAddr() net.Addr { return c.remote }
