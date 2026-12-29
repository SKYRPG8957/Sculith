package main

import (
	"bufio"
	"fmt"
	"math"
	"os"
	"time"

	"github.com/df-mc/dragonfly/server/world"
	"github.com/df-mc/dragonfly/server/world/chunk"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// Keep the normal idle timeout in force while the observer stands still.
func keepObserverConnected(c *minecraft.Conn, leaving <-chan struct{}) {
	tick := time.NewTicker(time.Second)
	defer tick.Stop()
	for {
		select {
		case <-leaving:
			return
		case now := <-tick.C:
			if err := c.WritePacket(&packet.NetworkStackLatency{Timestamp: now.UnixNano()}); err != nil || c.Flush() != nil {
				_ = c.Close()
				return
			}
		}
	}
}

func observeReconnect(c *minecraft.Conn, watchEnd, travel bool) error {
	data := c.GameData()
	var emeraldID int32
	for _, item := range data.Items {
		if item.Name == "minecraft:emerald" {
			emeraldID = int32(item.RuntimeID)
			break
		}
	}
	if emeraldID == 0 {
		return fmt.Errorf("emerald missing from Bedrock item registry")
	}
	position := data.PlayerPosition
	fmt.Printf("RECONNECT_BEDROCK_READY protocol=%d xyz=%.3f,%.3f,%.3f\n", protocol.CurrentProtocol, position[0], position[1], position[2])
	c.SetReadDeadline(time.Time{})
	leaving := make(chan struct{})
	go func() {
		bufio.NewScanner(os.Stdin).Scan()
		close(leaving)
		_ = c.Close()
	}()
	if watchEnd || travel {
		go keepObserverConnected(c, leaving)
	}

	reportStack := func(stack protocol.ItemStack) {
		fmt.Printf("RECONNECT_BEDROCK_SLOT emerald=%t count=%d\n", stack.NetworkID == emeraldID, stack.Count)
	}
	input := protocol.NewInputFlagsFromIDs(packet.InputFlagCount, []int32{packet.InputFlagHandledTeleport})
	var tick uint64
	pendingRespawn := false
	var destination *packet.ChangeDimension
	var registry world.BlockRegistry
	if travel {
		registry = world.NewBlockRegistry()
		registry.Finalize()
	}
	for {
		incoming, err := c.ReadPacket()
		if err != nil {
			select {
			case <-leaving:
				return nil
			default:
				return fmt.Errorf("Bedrock reconnect probe read: %w", err)
			}
		}
		var reply packet.Packet
		switch p := incoming.(type) {
		case *packet.AddActor:
			if watchEnd {
				switch p.EntityType {
				case "minecraft:ender_dragon", "minecraft:ender_crystal", "minecraft:dragon_fireball", "minecraft:area_effect_cloud":
					fmt.Printf("END_ACTOR %s %d\n", p.EntityType, p.EntityRuntimeID)
				}
			}
		case *packet.PlaySound:
			if watchEnd && (p.SoundName == "mob.enderdragon.growl" || p.SoundName == "mob.ghast.fireball") {
				fmt.Println("END_SOUND", p.SoundName)
			}
		case *packet.ChangeDimension:
			if watchEnd {
				fmt.Println("END_DIMENSION", p.Dimension)
			} else if travel {
				destination = p
				fmt.Printf("RECONNECT_BEDROCK_DIMENSION dim=%d xyz=%.3f,%.3f,%.3f\n", p.Dimension, p.Position[0], p.Position[1], p.Position[2])
			}
			reply = &packet.PlayerAction{EntityRuntimeID: data.EntityRuntimeID, ActionType: protocol.PlayerActionDimensionChangeDone}
		case *packet.LevelChunk:
			if destination == nil || p.Dimension != destination.Dimension {
				continue
			}
			cx := int32(math.Floor(float64(destination.Position[0]) / 16))
			cz := int32(math.Floor(float64(destination.Position[2]) / 16))
			if p.Position == (protocol.ChunkPos{cx, cz}) {
				if err := checkPortalColumn(p, destination, registry, data.UseBlockNetworkIDHashes); err != nil {
					return err
				}
				fmt.Printf("RECONNECT_BEDROCK_TERRAIN dim=%d x=%d z=%d sections=%d bytes=%d\n", p.Dimension, cx, cz, p.SubChunkCount, len(p.RawPayload))
				destination = nil
			}
		case *packet.MovePlayer:
			if p.EntityRuntimeID != data.EntityRuntimeID || p.Mode != packet.MoveModeTeleport {
				continue
			}
			tick++
			position = p.Position
			fmt.Printf("RECONNECT_BEDROCK_MOVED xyz=%.3f,%.3f,%.3f\n", position[0], position[1], position[2])
			reply = &packet.PlayerAuthInput{Position: position, Tick: tick, InputMode: packet.InputModeMouse, PlayMode: packet.PlayModeScreen, InputData: input}
		case *packet.Respawn:
			if p.EntityRuntimeID != data.EntityRuntimeID {
				return fmt.Errorf("unexpected respawn target %d", p.EntityRuntimeID)
			}
			switch p.State {
			case packet.RespawnStateSearchingForSpawn:
				if pendingRespawn {
					return fmt.Errorf("duplicate respawn search")
				}
				pendingRespawn = true
				reply = &packet.Respawn{Position: p.Position, State: packet.RespawnStateClientReadyToSpawn, EntityRuntimeID: data.EntityRuntimeID}
			case packet.RespawnStateReadyToSpawn:
				if !pendingRespawn {
					return fmt.Errorf("respawn ready before search")
				}
				pendingRespawn = false
				fmt.Println("RECONNECT_BEDROCK_RESPAWN_READY")
				reply = &packet.PlayerAction{EntityRuntimeID: data.EntityRuntimeID, ActionType: protocol.PlayerActionRespawn}
			default:
				return fmt.Errorf("unexpected respawn state %d", p.State)
			}
		case *packet.InventoryContent:
			if p.WindowID == 0 && len(p.Content) > 0 {
				reportStack(p.Content[0].Stack)
			}
		case *packet.InventorySlot:
			if p.WindowID == 0 && p.Slot == 0 {
				reportStack(p.NewItem.Stack)
			}
		}
		if reply != nil {
			if err := c.WritePacket(reply); err != nil {
				return err
			}
			if err := c.Flush(); err != nil {
				return err
			}
		}
	}
}

// Decode the destination column as a client would. A nonempty payload
// alone does not prove that the portal or its supporting blocks arrived.
func checkPortalColumn(p *packet.LevelChunk, dest *packet.ChangeDimension, registry world.BlockRegistry, hashed bool) error {
	height := world.Overworld.Range()
	if p.Dimension == 1 {
		height = world.Nether.Range()
	}
	column, err := chunk.NetworkDecode(registry, p.RawPayload, int(p.SubChunkCount), height)
	if err != nil {
		return fmt.Errorf("portal dimension %d column %v: %w", p.Dimension, p.Position, err)
	}
	x := int(math.Floor(float64(dest.Position[0])))
	y := int(math.Floor(float64(dest.Position[1])))
	z := int(math.Floor(float64(dest.Position[2])))
	if y <= height.Min() || y >= height.Max() {
		return fmt.Errorf("portal at %v outside height range %v", dest.Position, height)
	}
	for i, want := range []string{"minecraft:obsidian", "minecraft:portal", "minecraft:portal"} {
		by := int16(y + i - 1)
		rid := column.Block(uint8(x&15), by, uint8(z&15), 0)
		if hashed {
			raw, ok := registry.HashToRuntimeID(rid)
			if !ok {
				return fmt.Errorf("unknown portal frame block %d at %d %d %d", rid, x, by, z)
			}
			rid = raw
		}
		name, _, ok := registry.RuntimeIDToState(rid)
		if !ok || name != want {
			return fmt.Errorf("portal column at %d %d %d: got %q (id %d), want %s", x, by, z, name, rid, want)
		}
	}
	return nil
}
