package main

import (
	"fmt"
	"strings"
	"time"

	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// The two viewers receive the same world. Emit only the fields used by the
// fixture, ending at the marker actor sent after the last conversion.
func observeWinterEvents(c *minecraft.Conn) error {
	c.SetReadDeadline(time.Now().Add(60 * time.Second))
	fmt.Printf("WINTER_READY %d\n", protocol.CurrentProtocol)
	for {
		msg, err := c.ReadPacket()
		if err != nil {
			return err
		}
		switch p := msg.(type) {
		case *packet.AddActor:
			switch p.EntityType {
			case "minecraft:iron_golem":
				fmt.Println("WINTER_END")
				return nil
			case "minecraft:falling_block":
				fmt.Printf("FALL %g %g %g %v\n", p.Position[0], p.Position[1], p.Position[2], p.EntityMetadata[protocol.EntityDataKeyVariant])
			case "minecraft:zombie", "minecraft:frostbite", "minecraft:drowned", "minecraft:husk":
				fmt.Printf("MOB %d %d %s %g %g %g\n", p.EntityUniqueID, p.EntityRuntimeID, p.EntityType, p.Position[0], p.Position[1], p.Position[2])
			}
		case *packet.SetActorData:
			if flags, ok := p.EntityMetadata[protocol.EntityDataKeyFlags].(int64); ok {
				fmt.Printf("FLAGS %d %d\n", p.EntityRuntimeID, flags)
			}
		case *packet.RemoveActor:
			fmt.Printf("REMOVE %d\n", p.EntityUniqueID)
		case *packet.LevelEvent:
			if p.EventType == 2021 || p.EventType == 1064 {
				fmt.Printf("IMPACT %g %g %g %d %d\n", p.Position[0], p.Position[1], p.Position[2], p.EventType, p.EventData)
			}
		case *packet.LevelSoundEvent:
			if strings.Contains(p.SoundType, "convert_to_") {
				_, override := p.FireAtPosition.Value()
				fmt.Printf("CONVERT %d %s %s %t %g %g %g %d %t %t\n", p.EntityUniqueID, p.EntityType, p.SoundType, p.BabyMob,
					p.Position[0], p.Position[1], p.Position[2], p.ExtraData, p.DisableRelativeVolume, override)
			}
		}
	}
}
