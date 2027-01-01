package main

import (
	"net"

	"sculith-interop/internal/wireorder"

	"github.com/google/uuid"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// A re-spawn after a removal needs a new list entry. A later, correct
// spawn must not erase a missing entry at an earlier spawn.
type peerRoster struct {
	known  map[uuid.UUID]bool
	adds   int
	spawns int
	early  bool
}

func (r *peerRoster) observe(pk packet.Packet, name string) {
	switch p := pk.(type) {
	case *packet.PlayerList:
		if r.known == nil {
			r.known = make(map[uuid.UUID]bool)
		}
		for _, e := range p.Entries {
			if e.ActionType == protocol.PlayerListActionAdd {
				r.known[e.UUID] = true
				r.adds++
			} else {
				delete(r.known, e.UUID)
			}
		}
	case *packet.AddPlayer:
		if p.Username == name {
			r.spawns++
			r.early = r.early || !r.known[p.UUID]
		}
	}
}

func (r *peerRoster) ordered() bool {
	return r.spawns != 0 && !r.early
}

// The login reader may defer one packet while returning its successor.
// Measure the two server-only packet types before that handoff, keeping
// the order returned by ReadPacket for comparison. Motion stays untouched.
type rosterOrder struct {
	frames     *wireorder.Queue
	shield     int32
	wire, read peerRoster
	failed     bool
}

func newRosterOrder() *rosterOrder {
	return &rosterOrder{frames: wireorder.New(1024, 8<<20)}
}

func (o *rosterOrder) capture(h packet.Header, body []byte, _, _ net.Addr) {
	switch h.PacketID {
	case packet.IDPlayerList, packet.IDAddPlayer:
		o.frames.Capture(h.PacketID, body)
	}
}

func (o *rosterOrder) observe(pk packet.Packet, name string) error {
	switch pk.ID() {
	case packet.IDPlayerList, packet.IDAddPlayer:
		actual, err := o.frames.Next(o.shield)
		if err != nil {
			o.failed = true
			return err
		}
		o.wire.observe(actual, name)
		o.read.observe(pk, name)
	}
	return nil
}

func (o *rosterOrder) confirmed() bool {
	return !o.failed && o.wire.ordered() && o.wire.spawns == o.read.spawns
}
