package main

import (
	"fmt"
	"time"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// Bedrock addresses the payment through the UI, independently of the open window ID.
const beaconPaymentSlot = 27

func emptyBeaconSlot(v *packet.InventorySlot) bool {
	name, ok := v.Container.Value()
	return ok && name.ContainerID == protocol.ContainerBeaconPayment && v.WindowID == protocol.WindowIDUI &&
		v.Slot == beaconPaymentSlot && v.NewItem.Stack.Count == 0
}

func beaconActor(pk packet.Packet, pos protocol.BlockPos, primary, secondary int32) bool {
	v, ok := pk.(*packet.BlockActorData)
	return ok && v.Position == pos && v.NBTData["id"] == "Beacon" && v.NBTData["Levels"] == int32(4) &&
		v.NBTData["primary"] == primary && v.NBTData["secondary"] == secondary
}

func beaconPayment(reply protocol.ItemStackResponse, id int32, count byte) (int32, error) {
	if reply.RequestID != id || reply.Status != protocol.ItemStackResponseStatusOK {
		return 0, fmt.Errorf("beacon request %d: unexpected reply %+v", id, reply)
	}
	for _, info := range reply.ContainerInfo {
		if info.Container.ContainerID != protocol.ContainerBeaconPayment || len(info.SlotInfo) != 1 {
			continue
		}
		slot := info.SlotInfo[0]
		if slot.Slot == beaconPaymentSlot && slot.HotbarSlot == beaconPaymentSlot && slot.Count == count &&
			((count == 1 && slot.StackNetworkID > 0) || (count == 0 && slot.StackNetworkID == 0)) {
			return slot.StackNetworkID, nil
		}
	}
	return 0, fmt.Errorf("beacon request %d: expected payment count %d, got %+v", id, count, reply.ContainerInfo)
}

func sendBeaconPacket(c *inventoryClient, pk packet.Packet) error {
	if err := c.WritePacket(pk); err != nil {
		return err
	}
	return c.Flush()
}

func checkBeacon(c *inventoryClient, pos protocol.BlockPos) error {
	g := c.GameData()
	p := inventoryProbe{c: c, id: -2}
	for _, item := range g.Items {
		if item.Name == "minecraft:emerald" {
			p.expected[0] = int32(item.RuntimeID)
		}
	}

	// The first level scan can arrive on a world tick before the click.
	powered := false
	wait := func(stage string, ready func(packet.Packet) bool) error {
		return farmWait(&p, "beacon "+stage, func(pk packet.Packet) bool {
			powered = powered || beaconActor(pk, pos, 0, 0)
			return ready(pk)
		})
	}
	var move *packet.MovePlayer
	var block *packet.UpdateBlock
	if err := wait("setup", func(pk packet.Packet) bool {
		switch v := pk.(type) {
		case *packet.MovePlayer:
			if v.EntityRuntimeID == g.EntityRuntimeID && v.Mode == packet.MoveModeTeleport &&
				v.Position[0] == float32(pos[0])+.5 && v.Position[2] == float32(pos[2])-1.5 {
				move = v
			}
		case *packet.UpdateBlock:
			if v.Position == pos && v.Layer == 0 {
				block = v
			}
		}
		return block != nil && move != nil
	}); err != nil {
		return err
	}
	position := move.Position
	if err := sendBeaconPacket(c, &packet.PlayerAuthInput{
		Position: position, Tick: 1, InputMode: packet.InputModeMouse, PlayMode: packet.PlayModeScreen,
		InteractionModel: packet.InteractionModelCrosshair, CameraOrientation: mgl32.Vec3{0, 0, 1},
		Delta:     mgl32.Vec3{0, -.08, 0},
		InputData: protocol.NewInputFlagsFromIDs(packet.InputFlagCount, []int32{packet.InputFlagHandledTeleport, packet.InputFlagVerticalCollision}),
	}); err != nil {
		return err
	}
	fmt.Printf("BEACON_AT position=%v block=%v\n", position, pos)
	if err := wait("emeralds", func(packet.Packet) bool { return p.items[0].Stack.Count == 2 }); err != nil {
		return err
	}
	held := p.items[0]
	if p.expected[0] == 0 || held.Stack.NetworkID != p.expected[0] || held.StackNetworkID <= 0 {
		return fmt.Errorf("expected two emeralds with a positive stack ID in hotbar 0, got %+v", held)
	}
	if err := sendBeaconPacket(c, &packet.InventoryTransaction{TransactionData: &protocol.UseItemTransactionData{
		ActionType: protocol.UseItemActionClickBlock, TriggerType: protocol.TriggerTypePlayerInput,
		BlockPosition: pos, BlockFace: 1, HeldItem: held, Position: position,
		ClickedPosition: mgl32.Vec3{.5, 1, .5}, BlockRuntimeID: block.NewBlockRuntimeID,
	}}); err != nil {
		return err
	}
	var window byte
	empty := false
	if err := wait("menu", func(pk packet.Packet) bool {
		switch v := pk.(type) {
		case *packet.ContainerOpen:
			if v.ContainerType == protocol.ContainerTypeBeacon && v.ContainerPosition == pos {
				window = v.WindowID
			}
		case *packet.InventorySlot:
			empty = empty || emptyBeaconSlot(v)
		}
		return window != 0 && window != 0xff && powered && empty
	}); err != nil {
		return fmt.Errorf("window=%d powered=%t empty=%t: %w", window, powered, empty, err)
	}

	payment := protocol.StackRequestSlotInfo{
		Container: protocol.FullContainerName{ContainerID: protocol.ContainerBeaconPayment},
		Slot:      beaconPaymentSlot,
	}
	place := &protocol.PlaceStackRequestAction{}
	place.Count, place.Source, place.Destination = 1, p.slot(0), payment
	place.Source.Container.ContainerID = protocol.ContainerHotBar
	if err := p.run([]protocol.StackRequestAction{place}, true, map[int]uint16{0: 1}, 0, false); err != nil {
		return fmt.Errorf("beacon deposit: %w", err)
	}
	stackID, err := beaconPayment(p.reply, p.id, 1)
	if err != nil {
		return err
	}
	payment.StackNetworkID = stackID
	request := protocol.ItemStackRequest{RequestID: p.id - 2, Actions: []protocol.StackRequestAction{
		&protocol.BeaconPaymentStackRequestAction{PrimaryEffect: packet.EffectHaste, SecondaryEffect: packet.EffectRegeneration},
		&protocol.DestroyStackRequestAction{Count: 1, Source: payment},
	}}
	if err := sendBeaconPacket(c, &packet.ItemStackRequest{Requests: []protocol.ItemStackRequest{request}}); err != nil {
		return err
	}
	return checkBeaconPulse(&p, pos, window, request.RequestID)
}

func checkBeaconPulse(p *inventoryProbe, pos protocol.BlockPos, window byte, id int32) error {
	c := p.c
	var seen struct{ selected, cleared, confirmed, closed, inventory bool }
	pending := map[int32]byte{packet.EffectHaste: packet.MobEffectAdd, packet.EffectRegeneration: packet.MobEffectAdd}
	c.SetReadDeadline(time.Now().Add(15 * time.Second))
	for range 8192 {
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("beacon pulse %+v pending=%v: %w", seen, pending, err)
		}
		switch v := pk.(type) {
		case *packet.BlockActorData:
			seen.selected = seen.selected || beaconActor(v, pos, packet.EffectHaste, packet.EffectRegeneration)
		case *packet.InventorySlot:
			seen.cleared = seen.cleared || emptyBeaconSlot(v)
		case *packet.ItemStackResponse:
			if seen.confirmed || len(v.Responses) != 1 {
				return fmt.Errorf("unexpected beacon confirmation %+v", v.Responses)
			}
			if _, err := beaconPayment(v.Responses[0], id, 0); err != nil {
				return err
			}
			seen.confirmed = true
			closeMenu := &packet.ContainerClose{WindowID: window, ContainerType: protocol.ContainerTypeBeacon}
			if err := sendBeaconPacket(c, closeMenu); err != nil {
				return err
			}
		case *packet.ContainerClose:
			if !seen.confirmed || v.WindowID != window || v.ContainerType != protocol.ContainerTypeBeacon || v.ServerSide {
				return fmt.Errorf("unexpected beacon close %+v", v)
			}
			seen.closed = true
		case *packet.InventoryContent:
			if seen.closed && v.WindowID == protocol.WindowIDInventory && len(v.Content) == len(p.items) {
				for slot, item := range v.Content {
					if (slot == 0 && (item.Stack.Count != 1 || item.Stack.NetworkID != p.expected[0])) || (slot > 0 && item.Stack.Count != 0) {
						return fmt.Errorf("beacon close slot %d: %+v", slot, item)
					}
				}
				seen.inventory = true
			}
		case *packet.MobEffect:
			operation, wanted := pending[v.EffectType]
			if !wanted || v.EntityRuntimeID != c.GameData().EntityRuntimeID {
				continue
			}
			if v.Operation != operation || v.Amplifier != 0 || v.Duration != 340 || !v.Ambient || !v.Particles {
				return fmt.Errorf("unexpected beacon effect %+v", v)
			}
			// A pulse can fall between selection and close. In that case
			// require the next pulse to refresh the already active effect.
			if seen.closed {
				delete(pending, v.EffectType)
			} else {
				pending[v.EffectType] = packet.MobEffectModify
			}
		}
		if seen.selected && seen.cleared && seen.inventory && len(pending) == 0 {
			fmt.Printf("BEDROCK_BEACON_PASS protocol=%d levels=4 emeralds=1 haste=1 regeneration=1 ticks=340\n", protocol.CurrentProtocol)
			return nil
		}
	}
	return fmt.Errorf("incomplete beacon pulse %+v pending=%v", seen, pending)
}
