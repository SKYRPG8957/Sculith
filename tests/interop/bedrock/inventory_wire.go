package main

import (
	"net"
	"sync/atomic"

	"sculith-interop/internal/wireorder"

	"github.com/df-mc/go-nethernet"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

type inventoryClient struct {
	*minecraft.Conn
	frames *wireorder.Queue
	server atomic.Pointer[nethernet.Addr]
	shield int32
}

func newInventoryFrames(count int) *wireorder.Queue {
	return wireorder.New(count, 64<<10)
}

func (c *inventoryClient) attach(conn *minecraft.Conn) {
	c.Conn = conn
	for _, item := range conn.GameData().Items {
		if item.Name == "minecraft:shield" {
			c.shield = int32(item.RuntimeID)
			return
		}
	}
}

func inventoryCorrection(id uint32) bool {
	switch id {
	case packet.IDContainerOpen, packet.IDContainerClose, packet.IDItemStackResponse, packet.IDInventoryContent, packet.IDInventorySlot:
		return true
	}
	return false
}

func (c *inventoryClient) capture(h packet.Header, body []byte, src, _ net.Addr) {
	// PacketFunc sees both directions. StartGame is server-only and arrives
	// before play. The selected ICE candidate may change during a session.
	switch h.PacketID {
	case packet.IDStartGame:
		remote, _ := src.(*nethernet.Addr)
		c.server.Store(remote)
		return
	case packet.IDContainerClose:
		// An echoed close can be byte-for-byte identical to our request.
		peer, ok := src.(*nethernet.Addr)
		server := c.server.Load()
		if !ok || server == nil || peer.NetworkID != server.NetworkID || peer.ConnectionID != server.ConnectionID {
			return
		}
	}
	if inventoryCorrection(h.PacketID) {
		c.frames.Capture(h.PacketID, body)
	}
}

func (c *inventoryClient) ReadPacket() (packet.Packet, error) {
	pk, err := c.Conn.ReadPacket()
	if err != nil {
		return pk, err
	}
	return c.wireOrder(pk)
}

func (c *inventoryClient) wireOrder(decoded packet.Packet) (packet.Packet, error) {
	if !inventoryCorrection(decoded.ID()) {
		return decoded, nil
	}
	return c.frames.Next(c.shield)
}
