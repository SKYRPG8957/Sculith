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
	var catalog bool
	for n := 0; n < 8192; n++ {
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("winter actor=%d missing hands=%v drops=%v: %w", runtimeID, hands, drops, err)
		}
		switch v := pk.(type) {
		case *packet.CraftingData:
			if err := checkWinterRecipes(v, byID, legacy); err != nil {
				return err
			}
			catalog = true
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
		if catalog && len(hands) == 0 && len(drops) == 0 {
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

// Verify actual recipe outputs after the client's item registry is installed.
// Unlike inventory entries, the common recipe list is already byte-encoded.
func checkWinterRecipes(data *packet.CraftingData, byID map[int32]string, legacy bool) error {
	want := [3]int{1240, 2099, 216}
	state := uint32(418442961)
	if legacy {
		want = [3]int{1219, 2068, 210}
		state = 2498125071
	}
	got := [3]int{len(data.ShapedRecipes), len(data.ShapelessRecipes), len(data.PotionRecipes)}
	if want != got || !data.ClearRecipes {
		return fmt.Errorf("recipe counts %v, want %v, replace=%v", got, want, data.ClearRecipes)
	}
	var scaffold, shaped, cut bool
	for _, r := range data.ShapedRecipes {
		switch r.RecipeID {
		case "minecraft:scaffolding":
			scaffold = len(r.Output) == 1 && uint32(r.Output[0].BlockRuntimeID) == state
		case "minecraft:calcite_slab":
			shaped = len(r.Output) == 1 && r.Output[0].Count == 6 && byID[r.Output[0].NetworkID] == "minecraft:calcite_slab"
		}
	}
	for _, r := range data.ShapelessRecipes {
		if r.RecipeID == "minecraft:stonecutter_calcite_slab_from_calcite" {
			cut = r.Block == "stonecutter" && len(r.Output) == 1 && r.Output[0].Count == 2 && byID[r.Output[0].NetworkID] == "minecraft:calcite_slab"
		}
	}
	mixes := make(map[[2]int32]bool)
	for _, r := range data.PotionRecipes {
		if r.OutputPotionMetadata != 47 && r.OutputPotionMetadata != 48 {
			continue
		}
		source, item := int32(4), "minecraft:ice_ball"
		if r.OutputPotionMetadata == 48 {
			source, item = 47, "minecraft:redstone"
		}
		if r.InputPotionMetadata != source || byID[r.ReagentItemID] != item || r.OutputPotionID != r.InputPotionID {
			return fmt.Errorf("unexpected freezing mix %+v", r)
		}
		mixes[[2]int32{r.InputPotionID, r.OutputPotionMetadata}] = true
	}
	if !scaffold || shaped == legacy || cut == legacy || (legacy && len(mixes) != 0) || (!legacy && len(mixes) != 6) {
		return fmt.Errorf("protocol %d scaffolding=%v slab=%v cut=%v freezing=%d", protocol.CurrentProtocol, scaffold, shaped, cut, len(mixes))
	}
	return nil
}
