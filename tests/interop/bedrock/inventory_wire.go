package main

import (
	"bytes"
	"fmt"
	"net"
	"sync/atomic"

	"github.com/df-mc/go-nethernet"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// gophertunnel can move the response to its deferred list between ReadPacket's
// deferred check and its channel receive. The following correction can then
// surface first. PacketFunc runs before that handoff. Consume exactly one
// original inventory frame per decoded inventory packet, in wire order.
type inventoryClient struct {
	*minecraft.Conn
	frames   chan inventoryFrame
	server   atomic.Pointer[nethernet.Addr]
	overflow atomic.Bool
	shield   int32
}

type inventoryFrame struct {
	id   uint32
	body []byte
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
	if !inventoryCorrection(h.PacketID) {
		return
	}
	// The dialer's receive callback owns a copy. Never block its reader.
	if len(body) > 64<<10 {
		c.overflow.Store(true)
		return
	}
	select {
	case c.frames <- inventoryFrame{h.PacketID, body}:
	default:
		c.overflow.Store(true)
	}
}

func (c *inventoryClient) ReadPacket() (packet.Packet, error) {
	pk, err := c.Conn.ReadPacket()
	if err != nil {
		return pk, err
	}
	return c.wireOrder(pk)
}

func (c *inventoryClient) wireOrder(decoded packet.Packet) (pk packet.Packet, err error) {
	if !inventoryCorrection(decoded.ID()) {
		return decoded, nil
	}
	if c.overflow.Load() {
		return nil, fmt.Errorf("inventory wire capture exceeded its bounds")
	}
	var frame inventoryFrame
	select {
	case frame = <-c.frames:
	default:
		return nil, fmt.Errorf("inventory packet missing from wire capture")
	}
	switch frame.id {
	case packet.IDContainerOpen:
		pk = &packet.ContainerOpen{}
	case packet.IDContainerClose:
		pk = &packet.ContainerClose{}
	case packet.IDItemStackResponse:
		pk = &packet.ItemStackResponse{}
	case packet.IDInventoryContent:
		pk = &packet.InventoryContent{}
	case packet.IDInventorySlot:
		pk = &packet.InventorySlot{}
	default:
		return nil, fmt.Errorf("unexpected inventory frame %d", frame.id)
	}
	defer func() {
		if cause := recover(); cause != nil {
			pk, err = nil, fmt.Errorf("inventory frame %d: %v", frame.id, cause)
		}
	}()
	body := bytes.NewBuffer(frame.body)
	pk.Marshal(protocol.NewReader(body, c.shield, true))
	if body.Len() != 0 {
		return nil, fmt.Errorf("inventory frame %d has %d trailing bytes", frame.id, body.Len())
	}
	return pk, nil
}
