package main

import (
	"fmt"
	"time"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/nbt"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func mapOffer(update *packet.UpdateTrade, exhausted bool) (uint32, error) {
	var data struct {
		Recipes             []map[string]any
		TierExpRequirements []map[string]int32
	}
	if err := nbt.UnmarshalEncoding(update.SerialisedOffers, &data, nbt.NetworkLittleEndian); err != nil {
		return 0, err
	}
	if update.WindowType != protocol.ContainerTypeTrade || update.TradeTier != 1 || !update.NewTradeUI || len(data.Recipes) != 2 {
		return 0, fmt.Errorf("trade type=%d tier=%d recipes=%d", update.WindowType, update.TradeTier, len(data.Recipes))
	}
	offer := data.Recipes[0]
	buy, _ := offer["buyA"].(map[string]any)
	second, _ := offer["buyB"].(map[string]any)
	sell, _ := offer["sell"].(map[string]any)
	tag, _ := sell["tag"].(map[string]any)
	id, _ := offer["netId"].(int32)
	uses, limit := int32(0), int32(2)
	if exhausted {
		uses, limit = 2, 0
	}
	if id != 1 || offer["uses"] != uses || offer["maxUses"] != limit ||
		offer["buyCountA"] != int32(12) || buy["Name"] != "minecraft:emerald" || buy["Count"] != byte(15) ||
		second["Name"] != "minecraft:compass" || second["Count"] != byte(1) ||
		sell["Name"] != "minecraft:filled_map" || sell["Damage"] != int16(5) || tag["map_display_players"] != byte(1) || tag["display"] != nil || sell["Count"] != byte(1) ||
		tag["map_uuid"] != int64(1) || tag["map_name_index"] != int32(1) {
		return 0, fmt.Errorf("incorrect cartographer offer %+v", offer)
	}
	return uint32(id), nil
}

// Check the payment slots and the next result in each response, including selection.
func tradePreview(r protocol.ItemStackResponse, purchases byte) (int32, error) {
	left := 2 - purchases
	var preview int32
	type expected struct{ container, slot, count byte }
	wants := []expected{
		{protocol.ContainerTradeTwoIngredientOne, 4, 15 * left},
		{protocol.ContainerTradeTwoIngredientTwo, 5, left},
		{protocol.ContainerTradeTwoResultPreview, 50, min(left, 1)},
	}
	if purchases == 2 {
		wants = append(wants, expected{protocol.ContainerCraftingOutputPreview, 50, 0})
	}
	for _, want := range wants {
		found := false
		for _, g := range r.ContainerInfo {
			if g.Container.ContainerID != want.container {
				continue
			}
			for _, slot := range g.SlotInfo {
				if slot.Slot != want.slot {
					continue
				}
				if found || slot.Count != want.count || (slot.Count == 0 && slot.StackNetworkID != 0) || (slot.Count != 0 && slot.StackNetworkID <= 0) {
					return 0, fmt.Errorf("after %d purchases expected %+v, got %+v", purchases, want, g.SlotInfo)
				}
				found = true
				if want.container == protocol.ContainerTradeTwoResultPreview {
					preview = slot.StackNetworkID
				}
			}
		}
		if !found {
			return 0, fmt.Errorf("after %d purchases missing %+v in %+v", purchases, want, r.ContainerInfo)
		}
	}
	return preview, nil
}

// Use the offer ID and preview stack ID actually assigned by the server.
func checkTradeMap(conn *minecraft.Conn, player string, c *inventoryClient) error {
	c.attach(conn)
	c.SetReadDeadline(time.Now().Add(24 * time.Second))
	fmt.Printf("MAP_TRADE_READY protocol=%d player=%s\n", protocol.CurrentProtocol, player)
	p := inventoryProbe{c: c, id: -1}
	ids := map[string]int32{}
	for _, it := range c.GameData().Items {
		ids[it.Name] = int32(it.RuntimeID)
	}
	var pos mgl32.Vec3
	var actor uint64
	var opened, selected, awaitingInventory, closing, reopening bool
	var purchases, window byte
	var preview int32
	send := func(pk packet.Packet) error {
		if err := c.WritePacket(pk); err != nil {
			return err
		}
		return c.Flush()
	}
	request := func(action protocol.StackRequestAction) error {
		p.id -= 2
		return send(&packet.ItemStackRequest{Requests: []protocol.ItemStackRequest{{RequestID: p.id, Actions: []protocol.StackRequestAction{action}}}})
	}
	interact := func() error {
		return send(&packet.InventoryTransaction{TransactionData: &protocol.UseItemOnEntityTransactionData{
			TargetEntityRuntimeID: actor, ActionType: protocol.UseItemOnEntityActionInteract,
			HotBarSlot: 0, HeldItem: p.items[0], Position: pos, ClickedPosition: mgl32.Vec3{0, 1, 0},
		}})
	}
	takeNext := func() error {
		take := &protocol.TakeStackRequestAction{}
		take.Count, take.Destination = 1, p.slot(2+purchases)
		take.Source = protocol.StackRequestSlotInfo{Container: protocol.FullContainerName{ContainerID: protocol.ContainerTradeTwoResultPreview}, Slot: 50, StackNetworkID: preview}
		// The same result can be addressed by a generic output slot. It
		// must still charge both inputs and clear both previews on sellout.
		if purchases == 1 {
			take.Source.Container.ContainerID = protocol.ContainerCraftingOutputPreview
		}
		purchases++
		return request(take)
	}
	for range 32768 {
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("trade position=%v actor=%d opened=%t selected=%t purchases=%d reopening=%t inventory=%v: %w", pos, actor, opened, selected, purchases, reopening, []uint16{p.items[0].Stack.Count, p.items[1].Stack.Count, p.items[2].Stack.Count, p.items[3].Stack.Count}, err)
		}
		p.observe(pk)
		switch v := pk.(type) {
		case *packet.MovePlayer:
			if v.EntityRuntimeID != c.GameData().EntityRuntimeID || v.Mode != packet.MoveModeTeleport || v.Position[0] != 224.5 || v.Position[2] != 145.5 || pos[1] != 0 {
				continue
			}
			pos = v.Position
			if err := send(&packet.PlayerAuthInput{
				Position: pos, Tick: 1, InputMode: packet.InputModeMouse, PlayMode: packet.PlayModeScreen,
				InteractionModel: packet.InteractionModelCrosshair, CameraOrientation: mgl32.Vec3{0, 0, 1},
				Delta:     mgl32.Vec3{0, -.08, 0},
				InputData: protocol.NewInputFlagsFromIDs(packet.InputFlagCount, []int32{packet.InputFlagHandledTeleport, packet.InputFlagVerticalCollision}),
			}); err != nil {
				return err
			}
		case *packet.AddActor:
			if v.EntityType == "minecraft:villager_v2" && v.Position[0] == 224.5 && v.Position[2] == 147.5 {
				actor = v.EntityRuntimeID
			}
		case *packet.UpdateTrade:
			if !opened || selected && (!reopening || awaitingInventory || v.WindowID == window) {
				continue
			}
			id, err := mapOffer(v, reopening)
			if err != nil {
				return err
			}
			if reopening {
				fmt.Printf("PASS MAP_TRADE protocol=%d purchases=2 paid=30+2 uuid=1 exhausted=true\n", protocol.CurrentProtocol)
				return nil
			}
			selected, window = true, v.WindowID
			if err := request(&protocol.CraftRecipeStackRequestAction{RecipeNetworkID: id, NumberOfCrafts: 1}); err != nil {
				return err
			}
		case *packet.ItemStackResponse:
			for _, r := range v.Responses {
				if !selected || r.RequestID != p.id {
					continue
				}
				if r.Status != protocol.ItemStackResponseStatusOK {
					return fmt.Errorf("trade request %d status=%d", p.id, r.Status)
				}
				preview, err = tradePreview(r, purchases)
				if err != nil {
					return err
				}
				if purchases == 0 {
					if err := takeNext(); err != nil {
						return err
					}
				} else {
					awaitingInventory = true
				}
			}
		case *packet.InventoryContent:
			if !awaitingInventory || v.WindowID != protocol.WindowIDInventory || len(v.Content) != len(p.items) {
				continue
			}
			awaitingInventory = false
			for i, item := range p.items {
				if i >= 2 && i < 2+int(purchases) {
					if _, err := treasureUUID(item.Stack, ids["minecraft:filled_map"]); err != nil {
						return err
					}
				} else if item.Stack.Count != 0 {
					return fmt.Errorf("after %d purchases unexpected item %d x%d in slot %d", purchases, item.Stack.NetworkID, item.Stack.Count, i)
				}
			}
			if reopening {
				if err := interact(); err != nil {
					return err
				}
			} else if purchases == 1 {
				// Do not select the offer again. The first purchase supplied this preview.
				if err := takeNext(); err != nil {
					return err
				}
			} else {
				closing = true
				if err := send(&packet.ContainerClose{WindowID: window, ContainerType: protocol.ContainerTypeTrade}); err != nil {
					return err
				}
			}
		case *packet.ContainerClose:
			if closing && v.WindowID == window && v.ContainerType == protocol.ContainerTypeTrade && !v.ServerSide {
				// Check the post-close inventory for returned payment before reopening.
				closing, reopening, awaitingInventory = false, true, true
			}
		}
		if !opened && pos[1] != 0 && actor != 0 && p.items[0].Stack.Count == 30 && p.items[1].Stack.Count == 2 {
			if p.items[0].Stack.NetworkID != ids["minecraft:emerald"] || p.items[1].Stack.NetworkID != ids["minecraft:compass"] || p.items[2].Stack.Count != 0 || p.items[3].Stack.Count != 0 {
				return fmt.Errorf("incorrect trade inputs")
			}
			opened = true
			if err := interact(); err != nil {
				return err
			}
		}
	}
	return fmt.Errorf("trade packet budget exhausted")
}
