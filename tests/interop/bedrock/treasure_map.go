package main

import (
	"crypto/sha256"
	"fmt"
	"image/color"
	"time"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// Paper 26.4.1 seed zero, shipwreck map 0, before a player explores its area.
const treasurePreviewSHA256 = "6a195d7d80012cbe2a09e02a50d6d8ee4f0985e6195808e95126ed180ef6a3bd"

func treasureUUID(stack protocol.ItemStack, filled int32) (int64, error) {
	id, ok := stack.NBTData["map_uuid"].(int64)
	if stack.NetworkID != filled || stack.MetadataValue != 5 || stack.NBTData["map_display_players"] != byte(1) || stack.NBTData["display"] != nil || stack.Count != 1 || !ok || id != 1 || stack.NBTData["map_name_index"] != int32(1) {
		return 0, fmt.Errorf("unexpected map item=%d aux=%d count=%d tags=%v", stack.NetworkID, stack.MetadataValue, stack.Count, stack.NBTData)
	}
	return id, nil
}

func takeTreasureMap(c *inventoryClient, filled int32) (int64, bool, error) {
	g := c.GameData()
	pos := protocol.BlockPos{224, 62, 145}
	p := inventoryProbe{c: c, id: -1}
	var moved, accepted, emptied, closing, initial bool
	var source, hotbar int64
	for range 32768 {
		pk, err := c.ReadPacket()
		if err != nil {
			return 0, false, fmt.Errorf("treasure chest moved=%t window=%d source=%d accepted=%t emptied=%t hotbar=%d closing=%t: %w", moved, p.storageWindow, source, accepted, emptied, hotbar, closing, err)
		}
		p.observe(pk)
		switch v := pk.(type) {
		case *packet.MovePlayer:
			if moved || v.EntityRuntimeID != g.EntityRuntimeID || v.Mode != packet.MoveModeTeleport || v.Position[0] != 224.5 || v.Position[2] != 145.5 {
				continue
			}
			moved = true
			if err := c.WritePacket(&packet.PlayerAuthInput{
				Position: v.Position, Tick: 1, InputMode: packet.InputModeMouse, PlayMode: packet.PlayModeScreen,
				InteractionModel: packet.InteractionModelCrosshair, CameraOrientation: mgl32.Vec3{0, -1, 0},
				Delta:     mgl32.Vec3{0, -.08, 0},
				InputData: protocol.NewInputFlagsFromIDs(packet.InputFlagCount, []int32{packet.InputFlagHandledTeleport, packet.InputFlagVerticalCollision}),
			}); err != nil {
				return 0, false, err
			}
			if err := c.WritePacket(&packet.InventoryTransaction{TransactionData: &protocol.UseItemTransactionData{
				ActionType: protocol.UseItemActionClickBlock, TriggerType: protocol.TriggerTypePlayerInput,
				BlockPosition: pos, BlockFace: 1, HotBarSlot: 0, HeldItem: p.items[0], Position: v.Position,
				ClickedPosition: mgl32.Vec3{.5, 1, .5},
			}}); err != nil {
				return 0, false, err
			}
			if err := c.Flush(); err != nil {
				return 0, false, err
			}
		case *packet.ContainerOpen:
			if !moved || v.ContainerPosition != pos || v.ContainerType != protocol.ContainerTypeContainer || v.WindowID == 0 || v.WindowID == 0xff || p.storageWindow != 0 {
				return 0, false, fmt.Errorf("unexpected treasure window %+v", v)
			}
			p.storageWindow = uint32(v.WindowID)
		case *packet.InventoryContent:
			if accepted && v.WindowID == protocol.WindowIDInventory && len(v.Content) == len(p.items) {
				hotbar, err = treasureUUID(p.items[0].Stack, filled)
				if err != nil {
					return 0, false, err
				}
			}
			if p.storageWindow == 0 || v.WindowID != p.storageWindow {
				break
			}
			if len(v.Content) != 27 {
				return 0, false, fmt.Errorf("expected a single chest, got %d slots", len(v.Content))
			}
			item := v.Content[0]
			if accepted {
				if item.Stack.Count != 0 || item.Stack.NetworkID != 0 {
					return 0, false, fmt.Errorf("treasure chest retained slot 0 after transfer")
				}
				emptied = true
				break
			}
			if source != 0 {
				continue
			}
			source, err = treasureUUID(item.Stack, filled)
			if err != nil {
				return 0, false, err
			}
			if item.StackNetworkID <= 0 || p.items[0].Stack.Count != 0 {
				return 0, false, fmt.Errorf("invalid chest stack ID %d or occupied hotbar", item.StackNetworkID)
			}
			take := &protocol.TakeStackRequestAction{}
			take.Count, take.Destination = 1, p.slot(0)
			take.Source = protocol.StackRequestSlotInfo{Container: protocol.FullContainerName{ContainerID: protocol.ContainerLevelEntity}, Slot: 0, StackNetworkID: item.StackNetworkID}
			if err := c.WritePacket(&packet.ItemStackRequest{Requests: []protocol.ItemStackRequest{{RequestID: p.id, Actions: []protocol.StackRequestAction{take}}}}); err != nil {
				return 0, false, err
			}
			if err := c.Flush(); err != nil {
				return 0, false, err
			}
		case *packet.ItemStackResponse:
			for _, reply := range v.Responses {
				if reply.RequestID == p.id {
					if source == 0 || accepted || reply.Status != protocol.ItemStackResponseStatusOK {
						return 0, false, fmt.Errorf("unexpected treasure transfer response status=%d", reply.Status)
					}
					accepted = true
				}
			}
		case *packet.ContainerClose:
			if !closing || uint32(v.WindowID) != p.storageWindow || v.ContainerType != protocol.ContainerTypeContainer || v.ServerSide {
				return 0, false, fmt.Errorf("unexpected treasure close %+v", v)
			}
			return hotbar, initial, nil
		case *packet.ClientBoundMapItemData:
			// A map tick may interleave with the transfer and close corrections.
			if _, full := v.Pixels.Value(); full {
				if err := checkTreasureImage(v); err != nil {
					return 0, false, err
				}
				initial = true
			}
		}
		if !closing && accepted && emptied && hotbar == source {
			if err := c.WritePacket(&packet.ContainerClose{WindowID: byte(p.storageWindow), ContainerType: protocol.ContainerTypeContainer}); err != nil {
				return 0, false, err
			}
			if err := c.Flush(); err != nil {
				return 0, false, err
			}
			closing = true
			fmt.Printf("MAP_BEDROCK_TAKEN protocol=%d uuid=%d\n", protocol.CurrentProtocol, hotbar)
		}
	}
	return 0, false, fmt.Errorf("treasure chest packet budget exhausted")
}

func checkTreasureMap(c *minecraft.Conn, player string, inventory *inventoryClient) error {
	var filled int32
	for _, item := range c.GameData().Items {
		if item.Name == "minecraft:filled_map" {
			filled = int32(item.RuntimeID)
			break
		}
	}
	if filled == 0 {
		return fmt.Errorf("filled_map missing from Bedrock registry")
	}
	c.SetReadDeadline(time.Now().Add(30 * time.Second))
	fmt.Printf("MAP_BEDROCK_READY protocol=%d player=%s\n", protocol.CurrentProtocol, player)
	var uuid int64
	var initial, requested bool
	if inventory.frames != nil {
		inventory.attach(c)
		var err error
		uuid, initial, err = takeTreasureMap(inventory, filled)
		if err != nil {
			return err
		}
	}
	for range 32768 {
		// The unsolicited first image can arrive before the slot update.
		// Require a second full image after requesting the actual item's UUID.
		if !requested && initial && uuid != 0 {
			if err := c.WritePacket(&packet.MapInfoRequest{MapID: uuid}); err != nil {
				return err
			}
			if err := c.Flush(); err != nil {
				return err
			}
			requested = true
			fmt.Printf("MAP_BEDROCK_REQUEST protocol=%d uuid=%d\n", protocol.CurrentProtocol, uuid)
		}
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("treasure map uuid=%d initial=%t requested=%t: %w", uuid, initial, requested, err)
		}
		var stack protocol.ItemStack
		switch p := pk.(type) {
		case *packet.InventoryContent:
			if p.WindowID == protocol.WindowIDInventory && len(p.Content) > 0 {
				stack = p.Content[0].Stack
			}
		case *packet.InventorySlot:
			if p.WindowID == protocol.WindowIDInventory && p.Slot == 0 {
				stack = p.NewItem.Stack
			}
		case *packet.ClientBoundMapItemData:
			if _, full := p.Pixels.Value(); !full {
				continue // periodic cursor-only update
			}
			if err := checkTreasureImage(p); err != nil {
				return err
			}
			if requested && p.MapID == uuid {
				fmt.Printf("PASS MAP_BEDROCK protocol=%d uuid=%d scale=1 center=64,-448 marker=-54,105 aux=5 tint=ffffffff pixels=16384 sha256=%s\n", protocol.CurrentProtocol, uuid, treasurePreviewSHA256)
				return nil
			}
			initial = true
		}
		if stack.NetworkID == filled {
			uuid, err = treasureUUID(stack, filled)
			if err != nil {
				return err
			}
		}
	}
	return fmt.Errorf("treasure map packet budget exhausted uuid=%d initial=%t requested=%t", uuid, initial, requested)
}

func checkTreasureImage(p *packet.ClientBoundMapItemData) error {
	scale, ok := p.Scale.Value()
	if p.MapID != 1 || p.Dimension != 0 || p.LockedMap || p.Origin != (protocol.BlockPos{64, 0, -448}) || !ok || scale != 1 {
		return fmt.Errorf("treasure map id=%d dimension=%d locked=%t center=%v scale=%d", p.MapID, p.Dimension, p.LockedMap, p.Origin, scale)
	}
	decorations, _ := p.Decorations.Value()
	crosses := 0
	for _, d := range decorations {
		if d.Type != protocol.MapDecorationTypeCrossWhite {
			continue // the player cursor is optional
		}
		crosses++
		if int8(d.X) != -54 || int8(d.Y) != 105 || d.Rotation != 8 || d.Colour != (color.RGBA{R: 255, G: 255, B: 255, A: 255}) {
			return fmt.Errorf("treasure cross at %d,%d rotation=%d colour=%v", int8(d.X), int8(d.Y), d.Rotation, d.Colour)
		}
	}
	if crosses != 1 {
		return fmt.Errorf("expected one treasure cross, got %d", crosses)
	}
	w, hasW := p.Width.Value()
	h, hasH := p.Height.Value()
	x, hasX := p.XOffset.Value()
	y, hasY := p.YOffset.Value()
	pixels, _ := p.Pixels.Value()
	if !hasW || !hasH || !hasX || !hasY || w != 128 || h != 128 || x != 0 || y != 0 || len(pixels) != 128*128 {
		return fmt.Errorf("treasure map patch %dx%d at %d,%d pixels=%d", w, h, x, y, len(pixels))
	}
	// Gophertunnel's BEARGB reader swaps R and B for raw RGBA image bytes.
	// Recover the Java palette indices for the sea and shoreline shades.
	ink := map[color.RGBA]byte{
		{}:                              0,
		{R: 36, G: 89, B: 152, A: 255}:  60,
		{R: 44, G: 109, B: 186, A: 255}: 61,
		{R: 51, G: 127, B: 216, A: 255}: 62,
		{R: 27, G: 67, B: 114, A: 255}:  63,
		{R: 44, G: 65, B: 88, A: 255}:   105,
		{R: 27, G: 40, B: 54, A: 255}:   107,
	}
	var palette [128 * 128]byte
	for i, pixel := range pixels {
		index, ok := ink[pixel]
		if !ok {
			return fmt.Errorf("unexpected treasure pixel %d,%d: %v", i%128, i/128, pixel)
		}
		palette[i] = index
	}
	if got := fmt.Sprintf("%x", sha256.Sum256(palette[:])); got != treasurePreviewSHA256 {
		return fmt.Errorf("treasure map palette SHA-256 %s", got)
	}
	return nil
}
