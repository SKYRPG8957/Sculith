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

func particleCommandPackets() packetList {
	level := func(id int32, x float32) packet.Packet {
		return &packet.LevelEvent{EventType: packet.LevelEventParticleLegacyEvent | id, Position: mgl32.Vec3{x, -60.5, 3.875}}
	}
	named := func(name string, x float32) packet.Packet {
		return &packet.SpawnParticleEffect{EntityUniqueID: -1, Position: mgl32.Vec3{x, -60.5, 3.875}, ParticleName: "minecraft:" + name}
	}
	freezing := level(76, 3.25)
	if protocol.CurrentProtocol == 2259 {
		freezing = named("freezing_ambient", 3.25)
	}
	return packetList{
		level(20, 1.25), level(49, 2.25), level(49, 2.25), freezing, level(20, 5.25),
		named("basic_flame_particle", 7.25), named("eyeblossom_open", 8.25), named("falling_dust", 9.25),
		named("geyser_base", 10.25), level(60, 6.25),
	}
}

func TestParticleCommandsFollowWireOrder(t *testing.T) {
	swapLast := func(l packetList) packetList {
		l[len(l)-2], l[len(l)-1] = l[len(l)-1], l[len(l)-2]
		return l
	}
	for _, tc := range []struct {
		name        string
		wire, reads packetList
		valid       bool
	}{
		{"in order", particleCommandPackets(), particleCommandPackets(), true},
		{"swapped by the client library", particleCommandPackets(), swapLast(particleCommandPackets()), true},
		{"swapped by the server", swapLast(particleCommandPackets()), swapLast(particleCommandPackets()), false},
		{"swapped by both", swapLast(particleCommandPackets()), particleCommandPackets(), false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			reads := append(packetList{&packet.NetworkStackLatency{}}, tc.reads...)
			c := &particleReader{packetSource: &reads, frames: newParticleFrames()}
			for _, pk := range tc.wire {
				var body bytes.Buffer
				pk.Marshal(protocol.NewWriter(&body, 0))
				c.capture(packet.Header{PacketID: pk.ID()}, body.Bytes(), nil, nil)
			}
			if err := checkParticleCommands(c); (err == nil) != tc.valid {
				t.Fatalf("valid %v, got %v", tc.valid, err)
			}
		})
	}
}
