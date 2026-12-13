package main

import (
	"bufio"
	"fmt"
	"os"
	"time"

	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func observeReconnect(c *minecraft.Conn) error {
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

	reportStack := func(stack protocol.ItemStack) {
		fmt.Printf("RECONNECT_BEDROCK_SLOT emerald=%t count=%d\n", stack.NetworkID == emeraldID, stack.Count)
	}
	input := protocol.NewInputFlagsFromIDs(packet.InputFlagCount, []int32{packet.InputFlagHandledTeleport})
	var tick uint64
	pendingRespawn := false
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
		case *packet.ChangeDimension:
			reply = &packet.PlayerAction{EntityRuntimeID: data.EntityRuntimeID, ActionType: protocol.PlayerActionDimensionChangeDone}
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
