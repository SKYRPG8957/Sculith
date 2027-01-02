package main

import (
	"fmt"
	"io"
	"time"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// RemoveActor carries the unique ID. The harness matches each edition's IDs
// to the same spawn positions and waits for an ordered end marker.
func observeArrowEvents(c *wireReader, out io.Writer) error {
	c.SetReadDeadline(time.Now().Add(60 * time.Second))
	fmt.Fprintf(out, "ARROWS_READY %d\n", protocol.CurrentProtocol)
	for {
		msg, err := c.ReadPacket()
		if err != nil {
			return err
		}
		switch p := msg.(type) {
		case *packet.AddActor:
			switch p.EntityType {
			case "minecraft:arrow":
				fmt.Fprintf(out, "ARROW %d %.9g\n", p.EntityUniqueID, p.Position[0])
			case "minecraft:iron_golem":
				fmt.Fprintln(out, "ARROWS_END")
				return nil
			}
		case *packet.RemoveActor:
			fmt.Fprintf(out, "REMOVE %d\n", p.EntityUniqueID)
		}
	}
}
