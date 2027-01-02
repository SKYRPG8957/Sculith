package main

import (
	"bytes"
	"io"
	"testing"
	"time"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

type packetList []packet.Packet

func (l *packetList) ReadPacket() (packet.Packet, error) {
	if len(*l) == 0 {
		return nil, io.EOF
	}
	pk := (*l)[0]
	*l = (*l)[1:]
	return pk, nil
}

func (*packetList) SetReadDeadline(time.Time) error { return nil }

// receivePackets gives r the packets in wire order, and the order in which the library returns them.
func receivePackets(r *wireReader, wire, reads packetList) {
	r.packetSource = &reads
	for _, pk := range wire {
		var body bytes.Buffer
		pk.Marshal(protocol.NewWriter(&body, 0))
		r.capture(packet.Header{PacketID: pk.ID()}, body.Bytes(), nil, nil)
	}
}

func TestArrowEventsFollowWireOrder(t *testing.T) {
	arrow := func(id int64, x float32) packet.Packet {
		return &packet.AddActor{EntityUniqueID: id, EntityRuntimeID: uint64(id), EntityType: "minecraft:arrow", Position: mgl32.Vec3{x, -51, 8.5}}
	}
	first, second := arrow(5, 10), arrow(6, 10.5)
	end := &packet.AddActor{EntityUniqueID: 7, EntityRuntimeID: 7, EntityType: "minecraft:iron_golem"}
	removeFirst, removeSecond := &packet.RemoveActor{EntityUniqueID: 5}, &packet.RemoveActor{EntityUniqueID: 6}
	wire := packetList{first, second, removeSecond, removeFirst, end}
	other := &packet.NetworkStackLatency{}
	for _, reads := range []packetList{
		{first, other, second, removeSecond, removeFirst, end},
		{second, first, other, removeFirst, removeSecond, end},
		{first, second, removeSecond, end, removeFirst, other},
	} {
		c := newWireReader(packet.IDAddActor, packet.IDRemoveActor)
		receivePackets(&c, wire, reads)
		var out bytes.Buffer
		if err := observeArrowEvents(&c, &out); err != nil {
			t.Fatal(err)
		}
		_, got, _ := bytes.Cut(out.Bytes(), []byte("\n"))
		if want := "ARROW 5 10\nARROW 6 10.5\nREMOVE 6\nREMOVE 5\nARROWS_END\n"; string(got) != want {
			t.Fatalf("got %q, want %q", got, want)
		}
	}
}
