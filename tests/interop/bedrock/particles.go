package main

import (
	"fmt"
	"net"
	"time"

	"sculith-interop/internal/wireorder"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

type packetSource interface {
	ReadPacket() (packet.Packet, error)
	SetReadDeadline(time.Time) error
}

// particleReader returns particle packets in the order the server sent them.
// The source alone can swap two that arrive together.
type particleReader struct {
	packetSource
	frames *wireorder.Queue
}

func newParticleFrames() *wireorder.Queue {
	return wireorder.New(1024, 4<<10)
}

func particlePacket(id uint32) bool {
	return id == packet.IDLevelEvent || id == packet.IDSpawnParticleEffect
}

// Clients never send these packets, so the direction needs no check.
func (c *particleReader) capture(h packet.Header, body []byte, _, _ net.Addr) {
	if particlePacket(h.PacketID) {
		c.frames.Capture(h.PacketID, body)
	}
}

func (c *particleReader) ReadPacket() (packet.Packet, error) {
	pk, err := c.packetSource.ReadPacket()
	if err != nil || !particlePacket(pk.ID()) {
		return pk, err
	}
	return c.frames.Next(0)
}

func checkParticles(c *particleReader) error {
	if err := c.SetReadDeadline(time.Now().Add(15 * time.Second)); err != nil {
		return err
	}
	// Dragonfly's LevelEvent encoder uses legacy IDs 8 for Flame and 10 for Lava.
	remaining := map[int32]mgl32.Vec3{
		packet.LevelEventParticleLegacyEvent | 8:  {-1.25, -60.5, 3.875},
		packet.LevelEventParticleLegacyEvent | 10: {1.125, -60.25, 4.5},
	}
	for n := 0; n < 4096; n++ {
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("waiting for Bedrock particle events %v: %w", remaining, err)
		}
		event, ok := pk.(*packet.LevelEvent)
		if !ok {
			continue
		}
		position, expected := remaining[event.EventType]
		if !expected {
			continue
		}
		if event.Position != position || event.EventData != 0 {
			return fmt.Errorf("particle event %d: got position %v and data %d, expected position %v and data 0", event.EventType, event.Position, event.EventData, position)
		}
		delete(remaining, event.EventType)
		if len(remaining) == 0 {
			fmt.Println("PARTICLE_OK flame lava")
			return nil
		}
	}
	return fmt.Errorf("missing Bedrock particle events %v", remaining)
}

// The Python peer issues these commands only after both plugin events arrived.
// Read through the final bubble column so an unexpected viewer, duplicate,
// missing event, or short position cannot pass as a successful broadcast.
func checkParticleCommands(c *particleReader) error {
	if err := c.SetReadDeadline(time.Now().Add(20 * time.Second)); err != nil {
		return err
	}
	const base = packet.LevelEventParticleLegacyEvent
	// Negative IDs are local markers for named effects, never wire values.
	named := map[string]int32{
		"minecraft:freezing_ambient":     base | 76,
		"minecraft:basic_flame_particle": -1,
		"minecraft:eyeblossom_open":      -2,
		"minecraft:falling_dust":         -3,
		"minecraft:geyser_base":          -4,
	}
	expected := []struct {
		id int32
		x  float32
	}{
		{base | 20, 1.25},
		{base | 49, 2.25}, {base | 49, 2.25},
		{base | 76, 3.25},
		{base | 20, 5.25},
		{-1, 7.25}, {-2, 8.25}, {-3, 9.25}, {-4, 10.25},
		{base | 60, 6.25},
	}
	for n := 0; n < 4096; n++ {
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("particle commands, still waiting for %v: %w", expected, err)
		}
		var pos mgl32.Vec3
		var id int32
		switch p := pk.(type) {
		case *packet.LevelEvent:
			if p.EventType&base == 0 {
				continue
			}
			pos, id = p.Position, p.EventType
			if pos[1] != -60.5 || pos[2] != 3.875 {
				continue
			}
			if p.EventData != 0 || (id == base|76 && protocol.CurrentProtocol == 2259) {
				return fmt.Errorf("unexpected particle level event %+v", p)
			}
		case *packet.SpawnParticleEffect:
			if p.Position[1] != -60.5 || p.Position[2] != 3.875 {
				continue
			}
			event, ok := named[p.ParticleName]
			if !ok || (event == base|76 && protocol.CurrentProtocol != 2259) || p.EntityUniqueID != -1 || p.Dimension != 0 {
				return fmt.Errorf("unexpected named effect %+v", p)
			}
			pos, id = p.Position, event
		default:
			continue
		}
		next := expected[0]
		if id != next.id || pos != (mgl32.Vec3{next.x, -60.5, 3.875}) {
			return fmt.Errorf("unexpected particle id=%d at %v, want %+v", id, pos, next)
		}
		expected = expected[1:]
		if len(expected) == 0 {
			fmt.Println("PARTICLE_COMMANDS_OK heart dragon_breath freezing viewers bubble_column_up")
			return nil
		}
	}
	return fmt.Errorf("missing command effects %v", expected)
}
