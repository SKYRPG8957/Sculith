package main

import (
	"fmt"
	"time"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func checkParticles(c *minecraft.Conn) error {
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
