package main

import (
	"net"

	"sculith-interop/internal/wireorder"

	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// The publisher defines the circle used to accept each following column.
// A cache reply completes columns already received. Preserve these boundaries
// while leaving the login state machine and movement packets to gophertunnel.
type travelClient struct {
	*minecraft.Conn
	terrain *wireorder.Queue
}

func terrainPacket(id uint32) bool {
	switch id {
	case packet.IDNetworkChunkPublisherUpdate, packet.IDLevelChunk, packet.IDClientCacheMissResponse:
		return true
	}
	return false
}

func (c *travelClient) capture(h packet.Header, body []byte, _, _ net.Addr) {
	// All three packet IDs are server-only.
	if terrainPacket(h.PacketID) {
		c.terrain.Capture(h.PacketID, body)
	}
}

func (c *travelClient) ReadPacket() (packet.Packet, error) {
	pk, err := c.Conn.ReadPacket()
	if err != nil {
		return nil, err
	}
	return c.wireOrder(pk)
}

func (c *travelClient) wireOrder(pk packet.Packet) (packet.Packet, error) {
	if !terrainPacket(pk.ID()) {
		return pk, nil
	}
	return c.terrain.Next(0)
}
