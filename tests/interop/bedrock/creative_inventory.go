package main

import (
	"bytes"
	"fmt"
	"net"
	"sync"
	"time"

	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

type creativeRegistry struct {
	sync.Mutex
	items []protocol.CreativeItem
	err   error
}

func (r *creativeRegistry) observe(header packet.Header, payload []byte, _, _ net.Addr) {
	if header.PacketID != packet.IDCreativeContent {
		return
	}
	r.Lock()
	defer r.Unlock()
	defer func() {
		if err := recover(); err != nil {
			r.err = fmt.Errorf("creative content decode: %v", err)
		}
	}()
	// The catalogue exceeds the generic 1024-element Slice limit.
	reader := protocol.NewReader(bytes.NewBuffer(payload), 0, true)
	var groups, items uint32
	reader.Varuint32(&groups)
	if groups > 4096 {
		r.err = fmt.Errorf("creative group count %d exceeds fixture limit", groups)
		return
	}
	for i := uint32(0); i < groups; i++ {
		var group protocol.CreativeGroup
		group.Marshal(reader)
		if (group.Name == "") != (group.Icon.NetworkID == 0) {
			r.err = fmt.Errorf("creative group %d (%q) has unexpected icon %d", i, group.Name, group.Icon.NetworkID)
			return
		}
	}
	reader.Varuint32(&items)
	if items > 16384 {
		r.err = fmt.Errorf("creative item count %d exceeds fixture limit", items)
		return
	}
	r.items = make([]protocol.CreativeItem, items)
	for i := range r.items {
		r.items[i].Marshal(reader)
	}
}

func (r *creativeRegistry) item(c *minecraft.Conn, name string) (protocol.CreativeItem, error) {
	var runtime int32
	found := false
	for _, entry := range c.GameData().Items {
		if entry.Name == name {
			runtime = int32(entry.RuntimeID)
			found = true
			break
		}
	}
	r.Lock()
	defer r.Unlock()
	if r.err != nil {
		return protocol.CreativeItem{}, r.err
	}
	if found {
		for _, entry := range r.items {
			if entry.Item.NetworkID == runtime {
				return entry, nil
			}
		}
	}
	return protocol.CreativeItem{}, fmt.Errorf("missing creative entry %s", name)
}

// The full pack uses stable creative network IDs even when a previous client
// cannot display an entry. Check the decoded catalogue against its own registry.
func (r *creativeRegistry) checkCatalogue(c *minecraft.Conn) error {
	legacy := protocol.CurrentProtocol == 2225
	wantRegistry, wantCreative := 2109, 2016
	if legacy {
		wantRegistry, wantCreative = 2080, 1980
	}
	items := c.GameData().Items
	if len(items) != wantRegistry {
		return fmt.Errorf("protocol %d registry has %d items, expected %d", protocol.CurrentProtocol, len(items), wantRegistry)
	}
	byID := make(map[int32]string, len(items))
	byName := make(map[string]protocol.ItemEntry, len(items))
	for _, item := range items {
		id := int32(item.RuntimeID)
		if byID[id] != "" || byName[item.Name].Name != "" {
			return fmt.Errorf("duplicate item %s or runtime ID %d", item.Name, id)
		}
		byID[id], byName[item.Name] = item.Name, item
	}
	for _, name := range []string{"ice_ball", "calcite_double_slab", "music_disc_flurry", "chiseled_soulshale"} {
		if _, present := byName["minecraft:"+name]; present == legacy {
			return fmt.Errorf("wrong registry layout for %s", name)
		}
	}
	for name, oldID := range map[string]int16{"minecraft:icicle": -1247, "minecraft:ice_crystal": -1248} {
		entry, ok := byName[name]
		if !ok || entry.ComponentBased == legacy ||
			(legacy && (entry.RuntimeID != oldID || entry.Version != 2 || len(entry.Data) != 0)) ||
			(!legacy && (entry.Version != 1 || len(entry.Data) == 0)) {
			return fmt.Errorf("wrong component definition for %s", name)
		}
	}
	r.Lock()
	defer r.Unlock()
	if r.err != nil {
		return r.err
	}
	if len(r.items) != wantCreative {
		return fmt.Errorf("protocol %d creative list has %d entries, expected %d", protocol.CurrentProtocol, len(r.items), wantCreative)
	}
	seen := make(map[uint32]bool, len(r.items))
	foundScaffold, foundIce, foundSoulshale := false, false, false
	for _, entry := range r.items {
		id, stack := entry.CreativeItemNetworkID, entry.Item
		name := byID[stack.NetworkID]
		if id == 0 || seen[id] || name == "" {
			return fmt.Errorf("invalid creative ID %d or unregistered item %d", id, stack.NetworkID)
		}
		seen[id] = true
		switch name {
		case "minecraft:chiseled_soulshale":
			if foundSoulshale || legacy || entry.GroupIndex != 12 || stack.MetadataValue != 0 ||
				stack.Count != 1 || uint32(stack.BlockRuntimeID) != 2477663883 {
				return fmt.Errorf("invalid chiseled soulshale creative entry %d, group %d, count %d, data %d, hash %d", id, entry.GroupIndex, stack.Count, stack.MetadataValue, uint32(stack.BlockRuntimeID))
			}
			foundSoulshale = true
		case "minecraft:scaffolding":
			want := uint32(418442961)
			if legacy {
				want = 2498125071
			}
			if uint32(stack.BlockRuntimeID) != want {
				return fmt.Errorf("scaffolding hash %d, expected %d", uint32(stack.BlockRuntimeID), want)
			}
			foundScaffold = true
		case "minecraft:icicle", "minecraft:ice_crystal":
			foundIce = true
		}
	}
	if !foundScaffold || foundIce == legacy || foundSoulshale == legacy {
		return fmt.Errorf("unexpected creative entries for protocol %d", protocol.CurrentProtocol)
	}
	return nil
}

func checkCreativeInventory(c *minecraft.Conn, registry *creativeRegistry, creative bool) error {
	if err := registry.checkCatalogue(c); err != nil {
		return err
	}
	wantMode := int32(0)
	if creative {
		wantMode = 1
	}
	if c.GameData().PlayerGameMode != wantMode {
		return fmt.Errorf("creative test mode %d, expected %d", c.GameData().PlayerGameMode, wantMode)
	}
	entry, err := registry.item(c, "minecraft:diamond_block")
	if err != nil {
		return err
	}
	diamond := entry.CreativeItemNetworkID
	write := func(pk packet.Packet) error {
		if err := c.WritePacket(pk); err != nil {
			return err
		}
		return c.Flush()
	}
	var snapshot []protocol.ItemInstance
	expected := make(map[int]protocol.ItemStack)
	type requestCase struct {
		id                  uint32
		crafts, count, slot byte
		allowed             bool
	}
	tests := []requestCase{
		{diamond, 0, 64, 0, true}, {diamond, 1, 64, 1, true}, {diamond, 255, 64, 2, true},
		{diamond, 255, 255, 3, false}, {diamond, 1, 1, 1, false}, {diamond, 1, 64, 255, false},
		{0, 1, 64, 3, false}, {^uint32(0), 1, 64, 3, false},
	}
	// Match the actual creative ID sent by the server, independent of catalogue ordering.
	items := map[uint32]protocol.ItemStack{diamond: entry.Item}
	if protocol.CurrentProtocol == 2259 {
		shale, err := registry.item(c, "minecraft:chiseled_soulshale")
		if err != nil {
			return err
		}
		id := shale.CreativeItemNetworkID
		tests = append(tests, requestCase{id, 1, 64, 3, true})
		items[id] = shale.Item
	}
	for n, test := range tests {
		requestID := -int32(n + 1)
		take := &protocol.TakeStackRequestAction{}
		take.Count = test.count
		take.Source = protocol.StackRequestSlotInfo{
			Container: protocol.FullContainerName{ContainerID: protocol.ContainerCreatedOutput},
			Slot:      50, StackNetworkID: requestID,
		}
		take.Destination = protocol.StackRequestSlotInfo{
			Container: protocol.FullContainerName{ContainerID: protocol.ContainerCombinedHotBarAndInventory},
			Slot:      test.slot,
		}
		actions := []protocol.StackRequestAction{
			&protocol.CraftCreativeStackRequestAction{CreativeItemNetworkID: test.id, NumberOfCrafts: test.crafts}, take,
		}
		allowed := creative && test.allowed
		if creative && !allowed {
			// A rejected creative action must not leave a preceding inventory move applied.
			actions = append([]protocol.StackRequestAction{&protocol.SwapStackRequestAction{
				Source:      protocol.StackRequestSlotInfo{Container: take.Destination.Container, Slot: 0, StackNetworkID: snapshot[0].StackNetworkID},
				Destination: protocol.StackRequestSlotInfo{Container: take.Destination.Container, Slot: 8},
			}}, actions...)
		}
		if err := write(&packet.ItemStackRequest{Requests: []protocol.ItemStackRequest{{RequestID: requestID, Actions: actions}}}); err != nil {
			return err
		}
		c.SetReadDeadline(time.Now().Add(6 * time.Second))
		responded := false
		for j := 0; j < 4096 && !responded; j++ {
			pk, err := c.ReadPacket()
			if err != nil {
				return fmt.Errorf("creative request %d (responded=%t): %w", requestID, responded, err)
			}
			if response, ok := pk.(*packet.ItemStackResponse); ok {
				for _, entry := range response.Responses {
					if entry.RequestID == requestID {
						if (entry.Status == protocol.ItemStackResponseStatusOK) != allowed {
							return fmt.Errorf("creative=%t id=%d crafts=%d: status %d, allowed=%t", creative, test.id, test.crafts, entry.Status, allowed)
						}
						responded = true
					}
				}
			}
		}
		if !responded {
			return fmt.Errorf("missing creative inventory response")
		}
		if allowed {
			expected[int(test.slot)] = items[test.id]
		}
		// The stack response is followed by the authoritative inventory and cursor.
		// A separate pick-block action could change the contents being checked.
		cursor, synced := false, false
		for j := 0; j < 4096 && !(synced && cursor); j++ {
			pk, err := c.ReadPacket()
			if err != nil {
				return fmt.Errorf("creative request %d (responded=%t): %w", requestID, responded, err)
			}
			switch v := pk.(type) {
			case *packet.InventorySlot:
				if v.WindowID == 124 && v.Slot == 0 {
					if v.NewItem.Stack.Count != 0 {
						return fmt.Errorf("creative request %d left %d items on the cursor", requestID, v.NewItem.Stack.Count)
					}
					cursor = true
				}
			case *packet.AddItemActor:
				return fmt.Errorf("unexpected drop from creative request %d", requestID)
			case *packet.InventoryContent:
				if v.WindowID == 0 && len(v.Content) == 36 {
					for slot, item := range v.Content {
						if want, ok := expected[slot]; ok {
							if item.Stack.NetworkID != want.NetworkID || item.Stack.Count != 64 ||
								item.Stack.BlockRuntimeID != want.BlockRuntimeID || item.Stack.MetadataValue != want.MetadataValue {
								return fmt.Errorf("creative=%t crafts=%d: slot %d count=%d item=%d data=%d hash=%d", creative, test.crafts, slot, item.Stack.Count, item.Stack.NetworkID, item.Stack.MetadataValue, uint32(item.Stack.BlockRuntimeID))
							}
						} else if item.Stack.Count != 0 {
							return fmt.Errorf("rejected creative request changed slot %d", slot)
						}
					}
					snapshot, synced = v.Content, true
				}
			}
		}
		if !synced || !cursor {
			return fmt.Errorf("creative request %d: inventory=%t cursor=%t", requestID, synced, cursor)
		}
		fmt.Printf("CREATIVE mode=%d id=%d crafts=%d allowed=%t stacks=%d\n", wantMode, test.id, test.crafts, allowed, len(expected))
	}
	fmt.Println("PASS: creative mode permission, catalogue IDs and single-stack counts; rejected request keeps inventory")
	return nil
}
