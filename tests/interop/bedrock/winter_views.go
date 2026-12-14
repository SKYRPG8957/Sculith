package main

import (
	"fmt"

	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// Match each item against this client's registry. A runtime ID valid for the
// other observer may name an unrelated item or be completely absent here.
func checkWinterViews(c *minecraft.Conn) error {
	byID := make(map[int32]string)
	for _, item := range c.GameData().Items {
		byID[int32(item.RuntimeID)] = item.Name
	}
	actor := "minecraft:frostbite"
	// The fixture assigns a different stack size to each drop so that
	// control items and substitutions can arrive in any order.
	drops := map[uint16]string{
		2: "minecraft:ice_ball", 3: "minecraft:frostbite_spawn_egg",
		4: "minecraft:snowball", 5: "minecraft:zombie_spawn_egg",
		6: "minecraft:calcite_slab", 7: "minecraft:stone_brick_slab",
	}
	legacy := protocol.CurrentProtocol == 2225
	if legacy {
		actor = "minecraft:zombie"
		drops[2], drops[3], drops[6] = drops[4], drops[5], drops[7]
	}
	hands := map[byte]string{protocol.WindowIDInventory: drops[2], protocol.WindowIDOffHand: drops[3]}
	var runtimeID uint64
	var slab, control uint32
	for n := 0; n < 8192; n++ {
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("winter actor=%d missing hands=%v drops=%v: %w", runtimeID, hands, drops, err)
		}
		switch v := pk.(type) {
		case *packet.AddActor:
			if v.EntityType != "minecraft:frostbite" && v.EntityType != "minecraft:zombie" {
				continue
			}
			if v.EntityType != actor || v.EntityRuntimeID == 0 || runtimeID != 0 {
				return fmt.Errorf("unexpected actor %s ID %d", v.EntityType, v.EntityRuntimeID)
			}
			runtimeID = v.EntityRuntimeID
			fmt.Printf("WINTER_ACTOR id=%d type=%s\n", runtimeID, actor)
		case *packet.MobEquipment:
			if runtimeID == 0 || v.EntityRuntimeID != runtimeID || v.NewItem.Stack.NetworkID == 0 {
				continue
			}
			want, ok := hands[v.WindowID]
			id := v.NewItem.Stack.NetworkID
			if !ok || byID[id] != want {
				return fmt.Errorf("hand %d received %d (%s), want %s", v.WindowID, id, byID[id], want)
			}
			delete(hands, v.WindowID)
		case *packet.AddItemActor:
			stack := v.Item.Stack
			want, ok := drops[stack.Count]
			if !ok || byID[stack.NetworkID] != want || stack.MetadataValue != 0 {
				return fmt.Errorf("drop %d received %d (%s), want %s", stack.Count, stack.NetworkID, byID[stack.NetworkID], want)
			}
			switch stack.Count {
			case 6:
				slab = uint32(stack.BlockRuntimeID)
			case 7:
				control = uint32(stack.BlockRuntimeID)
			default:
				if stack.BlockRuntimeID != 0 {
					return fmt.Errorf("non-block drop %s includes a block state", want)
				}
			}
			delete(drops, stack.Count)
		}
		if len(hands) == 0 && len(drops) == 0 {
			if control == 0 || slab == 0 || (slab == control) != legacy {
				return fmt.Errorf("slab state %d, stone brick slab control %d", slab, control)
			}
			fmt.Printf("WINTER_ITEMS_READY protocol=%d actor=%s hands=2 drops=6 slab=%d control=%d\n",
				protocol.CurrentProtocol, actor, slab, control)
			return checkWinterBlocks(c)
		}
	}
	return fmt.Errorf("winter view packet budget exhausted")
}

// The test places two 5x5 grids. Record the first update at each position.
// A later support change at the same X and Z must not replace the observed block.
func checkWinterBlocks(c *minecraft.Conn) error {
	seen := make(map[protocol.BlockPos]bool)
	for n := 0; n < 8192; n++ {
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("received %d/50 winter blocks: %w", len(seen), err)
		}
		update, ok := pk.(*packet.UpdateBlock)
		if !ok || update.Layer != 0 {
			continue
		}
		pos := update.Position
		if pos[1] != -61 || pos[2] < 2 || pos[2] > 6 ||
			!((pos[0] >= 2 && pos[0] <= 6) || (pos[0] >= 9 && pos[0] <= 13)) || seen[pos] {
			continue
		}
		seen[pos] = true
		fmt.Printf("BLOCK %d %d %d %d\n", pos[0], pos[1], pos[2], update.NewBlockRuntimeID)
		if len(seen) == 50 {
			return nil
		}
	}
	return fmt.Errorf("winter block packet budget exhausted")
}
