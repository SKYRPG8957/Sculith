package main

import (
	"bytes"
	"testing"

	"sculith-interop/internal/wireorder"

	"github.com/google/uuid"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func TestRosterOrderAtSpawn(t *testing.T) {
	const peer = "Load008"
	id := uuid.UUID{8}
	entry := protocol.PlayerListEntry{UUID: id, Username: peer, ActionType: protocol.PlayerListActionAdd}
	list := &packet.PlayerList{Entries: []protocol.PlayerListEntry{entry}}
	other := &packet.PlayerList{Entries: []protocol.PlayerListEntry{
		{ActionType: protocol.PlayerListActionAdd, Username: "Other", UUID: uuid.UUID{7}},
	}}
	both := &packet.PlayerList{Entries: []protocol.PlayerListEntry{other.Entries[0], entry}}
	remove := &packet.PlayerList{Entries: []protocol.PlayerListEntry{
		{ActionType: protocol.PlayerListActionRemove, UUID: id},
	}}
	spawn := &packet.AddPlayer{UUID: id, Username: peer, EntityRuntimeID: 42}
	for _, tc := range []struct {
		name          string
		wire, reads   []packet.Packet
		want, decoded bool
	}{
		{"deferred list", []packet.Packet{list, spawn}, []packet.Packet{spawn, list}, true, false},
		{"premature actor", []packet.Packet{spawn, list}, []packet.Packet{list, spawn}, false, true},
		{"other UUID", []packet.Packet{other, spawn}, nil, false, false},
		{"multiple entries", []packet.Packet{both, spawn}, nil, true, true},
		{"removed", []packet.Packet{list, remove, spawn}, nil, false, false},
		{"listed again", []packet.Packet{list, spawn, remove, list, spawn}, nil, true, true},
		{"premature first spawn", []packet.Packet{spawn, list, spawn}, nil, false, false},
		{"no actor", []packet.Packet{list}, nil, false, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			o := newRosterOrder()
			o.capture(packet.Header{PacketID: packet.IDMovePlayer}, nil, nil, nil)
			for _, pk := range tc.wire {
				var body bytes.Buffer
				pk.Marshal(protocol.NewWriter(&body, 0))
				o.capture(packet.Header{PacketID: pk.ID()}, body.Bytes(), nil, nil)
			}
			reads := tc.reads
			if reads == nil {
				reads = tc.wire
			}
			for _, pk := range reads {
				if err := o.observe(pk, peer); err != nil {
					t.Fatal(err)
				}
			}
			if o.confirmed() != tc.want || o.read.ordered() != tc.decoded {
				t.Fatalf("wire %t, decoded %t", o.confirmed(), o.read.ordered())
			}
		})
	}
}

func TestRosterRejectsIncompleteCapture(t *testing.T) {
	p := &packet.PlayerList{}
	for _, body := range [][]byte{nil, {1}, {0, 1}, {0, 0, 0, 0, 0}} {
		o := &rosterOrder{frames: wireorder.New(1, 4)}
		o.wire.spawns, o.read.spawns = 1, 1
		if body != nil {
			o.capture(packet.Header{PacketID: p.ID()}, body, nil, nil)
		}
		if err := o.observe(p, "Load008"); err == nil || o.confirmed() {
			t.Fatalf("accepted missing, incomplete or oversized list %x", body)
		}
	}
}
