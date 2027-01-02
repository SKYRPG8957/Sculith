package main

import (
	"net"
	"slices"
	"time"

	"sculith-interop/internal/wireorder"

	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

type packetSource interface {
	ReadPacket() (packet.Packet, error)
	SetReadDeadline(time.Time) error
}

// wireReader returns packets with the chosen IDs in the order the server sent
// them. The source alone can swap two that arrive together. Choose only IDs
// that this client never sends, because PacketFunc sees both directions.
type wireReader struct {
	packetSource
	frames *wireorder.Queue
	ids    []uint32
}

func newWireReader(ids ...uint32) wireReader {
	return wireReader{frames: wireorder.New(4096, 16<<10), ids: ids}
}

func (r *wireReader) capture(h packet.Header, body []byte, _, _ net.Addr) {
	if slices.Contains(r.ids, h.PacketID) {
		r.frames.Capture(h.PacketID, body)
	}
}

func (r *wireReader) ReadPacket() (packet.Packet, error) {
	pk, err := r.packetSource.ReadPacket()
	if err != nil || !slices.Contains(r.ids, pk.ID()) {
		return pk, err
	}
	return r.frames.Next(0)
}
