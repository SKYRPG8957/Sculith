package main

import (
	"bufio"
	"fmt"
	"os"
	"time"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// The runner prepares the world only after the previous phase is complete.
// Never let an inventory reply consume the test animals' spawn packets.
func farmWait(p *inventoryProbe, stage string, ready func(packet.Packet) bool) error {
	p.c.SetReadDeadline(time.Now().Add(15 * time.Second))
	for n := 0; n < 8192; n++ {
		pk, err := p.c.ReadPacket()
		if err != nil {
			return fmt.Errorf("%s: %w", stage, err)
		}
		p.observe(pk)
		if _, drop := pk.(*packet.AddItemActor); drop {
			return fmt.Errorf("%s: unexpected drop", stage)
		}
		if ready(pk) {
			return nil
		}
	}
	return fmt.Errorf("%s: missing packets", stage)
}

func checkFarmPlay(c *inventoryClient) error {
	g := c.GameData()
	if g.PlayerGameMode != packet.GameTypeSurvival {
		return fmt.Errorf("farm probe must join in survival")
	}
	ids := map[string]int32{}
	for _, item := range g.Items {
		ids[item.Name] = int32(item.RuntimeID)
	}
	bucket, milk, meal := ids["minecraft:bucket"], ids["minecraft:milk_bucket"], ids["minecraft:bone_meal"]
	if bucket == 0 || milk == 0 || meal == 0 || bucket == milk || bucket == meal || milk == meal {
		return fmt.Errorf("invalid item registry: bucket=%d milk=%d meal=%d", bucket, milk, meal)
	}
	p := inventoryProbe{c: c}
	var position mgl32.Vec3
	if err := farmWait(&p, "farm teleport", func(pk packet.Packet) bool {
		m, ok := pk.(*packet.MovePlayer)
		if !ok || m.EntityRuntimeID != g.EntityRuntimeID || m.Mode != packet.MoveModeTeleport || m.Position[0] != 8.5 || m.Position[2] != 8.5 {
			return false
		}
		position = m.Position
		return true
	}); err != nil {
		return err
	}
	if err := c.WritePacket(&packet.PlayerAuthInput{
		Position: position, Tick: 1, InputMode: packet.InputModeMouse, PlayMode: packet.PlayModeScreen,
		InteractionModel: packet.InteractionModelCrosshair, CameraOrientation: mgl32.Vec3{0, 0, 1},
		Delta:     mgl32.Vec3{0, -.08, 0},
		InputData: protocol.NewInputFlagsFromIDs(packet.InputFlagCount, []int32{packet.InputFlagHandledTeleport, packet.InputFlagVerticalCollision}),
	}); err != nil {
		return err
	}
	if err := c.Flush(); err != nil {
		return err
	}
	fmt.Printf("FARM_AT protocol=%d position=%v\n", protocol.CurrentProtocol, position)
	if err := farmWait(&p, "seed", func(packet.Packet) bool {
		return p.items[0].Stack.Count == 6 && p.items[1].Stack.Count == 2
	}); err != nil {
		return err
	}
	if p.items[0].Stack.NetworkID != bucket || p.items[1].Stack.NetworkID != meal {
		return fmt.Errorf("expected six buckets and two bone meal")
	}

	// Make three stacks of two using actual stack requests. The second
	// interaction at each slot will consequently use its last empty bucket.
	counts := map[int]uint16{0: 6, 1: 2}
	p.expected[0], p.expected[1] = bucket, meal
	for _, slot := range []byte{2, 3} {
		take := &protocol.TakeStackRequestAction{}
		take.Count, take.Source, take.Destination = 2, p.slot(0), p.slot(slot)
		counts[0] -= 2
		counts[int(slot)], p.expected[slot] = 2, bucket
		if err := p.run([]protocol.StackRequestAction{take}, true, counts, 0, false); err != nil {
			return fmt.Errorf("split bucket slot %d: %w", slot, err)
		}
	}
	fmt.Println("FARM_READY")
	animals := []string{"minecraft:goat", "minecraft:cow", "minecraft:mooshroom"}
	actors := map[string]uint64{}
	root := protocol.BlockPos{8, -60, 10}
	var cane uint32
	if err := farmWait(&p, "farm targets", func(pk packet.Packet) bool {
		switch v := pk.(type) {
		case *packet.AddActor:
			for _, name := range animals {
				if name == v.EntityType && v.EntityRuntimeID != 0 {
					actors[name] = v.EntityRuntimeID
					fmt.Printf("FARM_ACTOR %s %d\n", name, v.EntityRuntimeID)
				}
			}
		case *packet.UpdateBlock:
			if v.Position == root && v.Layer == 0 {
				cane = v.NewBlockRuntimeID
			}
		}
		return len(actors) == len(animals) && cane != 0
	}); err != nil {
		return fmt.Errorf("actors=%v cane=%d: %w", actors, cane, err)
	}
	fmt.Printf("FARM_TARGETS root=%d\n", cane)
	gate := bufio.NewScanner(os.Stdin)
	if !gate.Scan() || gate.Text() != "play" {
		return fmt.Errorf("missing Java baseline")
	}

	// A legacy success response alone means only that the hand validated.
	// response() also requires a fresh matching 36-slot inventory and cursor.
	use := func(data protocol.InventoryTransactionData) error {
		p.id -= 2
		if err := c.WritePacket(&packet.InventoryTransaction{LegacyRequestID: p.id, TransactionData: data}); err != nil {
			return err
		}
		if err := c.Flush(); err != nil {
			return err
		}
		return p.response(true, counts, 0, false)
	}
	for _, before := range []int{2, 1} {
		for i, name := range animals {
			slot := []int{0, 2, 3}[i]
			destination := slot
			if before == 2 {
				destination = 4 + i
				counts[slot]--
			}
			counts[destination], p.expected[destination] = 1, milk
			err := use(&protocol.UseItemOnEntityTransactionData{
				TargetEntityRuntimeID: actors[name], ActionType: protocol.UseItemOnEntityActionInteract,
				HotBarSlot: int32(slot), HeldItem: p.items[slot], Position: position, ClickedPosition: mgl32.Vec3{0, .6, 0},
			})
			if err != nil {
				return fmt.Errorf("milk %s stack=%d: %w", name, before, err)
			}
			fmt.Printf("FARM_MILK %s stack=%d milk_slot=%d\n", name, before, destination)
		}
	}
	counts[1] = 1
	click := func() error {
		return use(&protocol.UseItemTransactionData{
			ActionType: protocol.UseItemActionClickBlock, TriggerType: protocol.TriggerTypePlayerInput,
			BlockPosition: root, BlockFace: 2, HotBarSlot: 1, HeldItem: p.items[1], Position: position,
			ClickedPosition: mgl32.Vec3{.5, .5, 0}, BlockRuntimeID: cane, ClientPrediction: protocol.ClientPredictionSuccess,
		})
	}
	if err := click(); err != nil {
		return fmt.Errorf("grow cane: %w", err)
	}
	fmt.Println("FARM_GROWN")
	if !gate.Scan() || gate.Text() != "repeat" {
		return fmt.Errorf("missing Java growth observation")
	}
	// The existing 3-high column has no room to grow. Check non-consumption.
	if err := click(); err != nil {
		return fmt.Errorf("repeat on mature cane: %w", err)
	}
	if err := p.noDrop(); err != nil {
		return err
	}
	fmt.Printf("FARM_PASS protocol=%d milk=6 meal=1\n", protocol.CurrentProtocol)
	return nil
}
