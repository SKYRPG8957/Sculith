package main

import (
	"fmt"
	"net"

	"sculith-interop/internal/wireorder"

	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// Decode in transport order, before ReadPacket can defer a preceding event.
// The survival client sends only input and never sends these event types.
func observeBlastEffects(h packet.Header, body []byte, _, _ net.Addr) {
	switch h.PacketID {
	case packet.IDLevelEvent, packet.IDLevelSoundEvent, packet.IDPlaySound:
	default:
		return
	}
	frame := wireorder.New(1, 1024)
	frame.Capture(h.PacketID, body)
	pk, err := frame.Next(0)
	if err != nil {
		fmt.Println("BLAST_EVENT decode_error", err)
		return
	}
	switch p := pk.(type) {
	case *packet.LevelEvent:
		if p.EventType == packet.LevelEventParticlesExplosion {
			fmt.Printf("BLAST_EVENT particles=%d data=%d xyz=%.3f,%.3f,%.3f\n", p.EventType, p.EventData, p.Position[0], p.Position[1], p.Position[2])
		}
	case *packet.LevelSoundEvent:
		if p.SoundType == packet.SoundEventExplode {
			fmt.Printf("BLAST_EVENT sound=%s data=%d global=%t xyz=%.3f,%.3f,%.3f\n", p.SoundType, p.ExtraData, p.DisableRelativeVolume, p.Position[0], p.Position[1], p.Position[2])
		}
	case *packet.PlaySound:
		if p.SoundName == "random.explode" {
			fmt.Println("BLAST_EVENT extra_sound", p.SoundName)
		}
	}
}
