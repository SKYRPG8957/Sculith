package main

import (
	"context"
	"crypto/sha256"
	"fmt"
	"github.com/df-mc/dragonfly/server/world"
	"github.com/df-mc/go-nethernet"
	"github.com/go-gl/mathgl/mgl32"
	"github.com/google/uuid"
	"github.com/pion/webrtc/v4"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
	"log/slog"
	"net"
	"os"
	"time"

	"sculith-interop/internal/loginprofile"
)

func run() error {
	var setting webrtc.SettingEngine
	setting.SetIncludeLoopbackCandidate(true)
	setting.SetNetworkTypes([]webrtc.NetworkType{webrtc.NetworkTypeUDP4})
	single := len(os.Args) == 3 && os.Args[2] == "--single-channel"
	beacon := len(os.Args) == 4 && os.Args[2] == "--section-fill" && os.Args[3] == "--beacon"
	sectionFill := beacon || (len(os.Args) == 3 && os.Args[2] == "--section-fill")
	checkBlasts := len(os.Args) == 3 && os.Args[2] == "--check-blast-effects"
	survival := checkBlasts || (len(os.Args) == 3 && os.Args[2] == "--survival")
	watchEnd := len(os.Args) == 3 && os.Args[2] == "--watch-end"
	travel := len(os.Args) == 3 && os.Args[2] == "--watch-portals"
	actorEvents := len(os.Args) == 3 && (os.Args[2] == "--winter-events" || os.Args[2] == "--arrow-events")
	iceCaves := len(os.Args) >= 3 && os.Args[2] == "--ice-caves"
	tradeMap := len(os.Args) == 3 && os.Args[2] == "--trade-map"
	treasureChest := len(os.Args) == 3 && os.Args[2] == "--treasure-chest"
	treasureMap := treasureChest || (len(os.Args) == 3 && os.Args[2] == "--treasure-map")
	if single || sectionFill || survival || watchEnd || travel || treasureMap || tradeMap || iceCaves || actorEvents {
		setting.SetIPFilter(loopbackOnly)
	}
	api := webrtc.NewAPI(webrtc.WithSettingEngine(setting))
	minecraft.RegisterNetwork("local-evaluation", func(log *slog.Logger) minecraft.Network {
		return minecraft.NetherNet{Log: log, Dialer: nethernet.Dialer{API: api}}
	})
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	if single {
		return singleChannel(ctx, api, os.Args[1])
	}
	d := minecraft.Dialer{}
	if len(os.Args) == 5 && os.Args[2] == "--pack-output" {
		d.DownloadResourcePack = func(id uuid.UUID, version string, _, _ int) bool {
			fmt.Printf("PACK OFFER id=%s version=%s\n", id, version)
			ticker := time.NewTicker(20 * time.Millisecond)
			defer ticker.Stop()
			for {
				if _, err := os.Stat(os.Args[4]); err == nil {
					return true
				}
				select {
				case <-ticker.C:
				case <-ctx.Done():
					return false
				}
			}
		}
	}
	var actors modelRegistry
	var pickActors actorPickRegistry
	var creativeItems creativeRegistry
	var inventory inventoryClient
	var ordered wireReader
	reconnect := len(os.Args) == 3 && os.Args[2] == "--reconnect"
	modelMode := len(os.Args) == 3 && (os.Args[2] == "--models-check" || os.Args[2] == "--model-snapshot" || os.Args[2] == "--model-unavailable")
	d.IdentityData.DisplayName = "ForkProbe"
	var ice iceCaveProbe
	if iceCaves {
		if err := ice.configure(&d, os.Args[3:]); err != nil {
			return err
		}
	}
	if tradeMap {
		d.IdentityData.DisplayName = fmt.Sprintf("TradeBed%d", protocol.CurrentProtocol)
		inventory.frames = newInventoryFrames(128)
		d.PacketFunc = inventory.capture
	}
	if treasureMap {
		d.IdentityData.DisplayName = fmt.Sprintf("MapBed%d", protocol.CurrentProtocol)
		d.IdentityData.Identity = "1157187b-5d4a-4752-bd14-1a4404314e4b"
		if treasureChest {
			inventory.frames = newInventoryFrames(128)
			d.PacketFunc = inventory.capture
		}
	}
	if survival {
		d.IdentityData.DisplayName = "SurvivalBedrock"
		if checkBlasts {
			d.PacketFunc = observeBlastEffects
		}
	}
	var section sectionProbe
	if sectionFill {
		section.configure(&d, beacon)
	}
	operatorCheck := len(os.Args) == 3 && (os.Args[2] == "--op-first" || os.Args[2] == "--op-rejoin" ||
		os.Args[2] == "--op-restart" || os.Args[2] == "--op-revoked")
	if len(os.Args) == 3 {
		switch os.Args[2] {
		case "--arrow-events":
			d.IdentityData.DisplayName = fmt.Sprintf("Arrows%d", protocol.CurrentProtocol)
			ordered = newWireReader(packet.IDAddActor, packet.IDRemoveActor)
			d.PacketFunc = ordered.capture
		case "--winter-events":
			d.IdentityData.DisplayName = fmt.Sprintf("Winter%d", protocol.CurrentProtocol)
			ordered = newWireReader(packet.IDAddActor, packet.IDSetActorData, packet.IDRemoveActor, packet.IDLevelEvent, packet.IDLevelSoundEvent)
			d.PacketFunc = ordered.capture
		case "--winter-live":
			d.IdentityData.DisplayName = fmt.Sprintf("Live%d", protocol.CurrentProtocol)
		case "--winter-late":
			d.IdentityData.DisplayName = fmt.Sprintf("Late%d", protocol.CurrentProtocol)
		}
	}
	if operatorCheck {
		d.IdentityData.DisplayName = "OpVerifier"
		d.IdentityData.Identity = "150869ea-419a-4689-81e3-3dbceedaac2a"
	}
	if reconnect || watchEnd || travel {
		d.IdentityData.DisplayName = "HandoffBedrock"
		d.IdentityData.Identity = "ef537841-7e70-4cdc-873c-7ec4d56a6de4"
	}
	if len(os.Args) == 3 {
		for option, name := range map[string]string{
			"--farm-play":          "FarmNative",
			"--inventory-requests": "InvSurvival", "--inventory-creative": "InvCreative", "--inventory-spectator": "InvSpectator",
			"--inventory-events": "InvDenyNative", "--inventory-mutate": "InvMutNative", "--inventory-drop-event": "DropDenyNative",
			"--legacy-inventory": "LegacyTxnNative", "--legacy-drop-veto": "LegacyDropDeny", "--legacy-held-veto": "LegacyHeldNative",
			"--click-events": "ClickDenyNative", "--click-mutation": "ClickMutNative",
			"--click-cursor": "ClickCurNative",
			"--destroy-deny": "EraseDenyNative", "--destroy-mutate": "EraseMutNative", "--destroy-allow": "EraseAllowNative",
			"--use-deny": "UseDenyNative", "--use-input-deny": "UseDenyInput", "--use-mutate": "UseMutNative", "--use-allow": "UseAllowNative",
			"--eat-deny": "EatDenyNative", "--eat-allow": "EatAllowNative",
			"--close-inventory": "CloseNative", "--close-mutate": "CloseMutNative",
			"--drag-allow": "DragNativeAllow", "--drag-veto": "DragNativeVeto", "--drag-edit": "DragNativeEdit",
			"--craft-allow": "CraftReference", "--craft-veto": "CraftVeto", "--craft-prep-veto": "CraftPrepVeto", "--craft-edit": "CraftEdit", "--craft-table": "CraftTable", "--craft-slab": "CraftSlab", "--craft-snow": "CraftSnow",
			"--storage-inventory":  "StoreNative",
			"--storage-click-deny": "StoreClickDeny", "--storage-mutate": "StoreMutNative", "--storage-drop-deny": "StoreDropDeny",
			"--storage-race": "RaceChestBed",
		} {
			if os.Args[2] == option {
				d.IdentityData.DisplayName = name
				inventory.frames = newInventoryFrames(128)
				d.PacketFunc = inventory.capture
			}
		}
	}
	if len(os.Args) == 3 && (os.Args[2] == "--particle-check" || os.Args[2] == "--particle-command-check") {
		d.IdentityData.DisplayName = "ParticleBedrock"
	}
	if len(os.Args) == 3 && os.Args[2] == "--creative-flow" {
		d.IdentityData.DisplayName = "FlowNative"
		d.PacketFunc = creativeItems.observe
	}
	if len(os.Args) == 3 && (os.Args[2] == "--creative-deny" || os.Args[2] == "--creative-mutate") {
		d.IdentityData.DisplayName = "CreateDenyNative"
		if os.Args[2] == "--creative-mutate" {
			d.IdentityData.DisplayName = "CreateMutNative"
		}
		d.PacketFunc = creativeItems.observe
	}
	tracking := len(os.Args) == 3 && (os.Args[2] == "--tracking-events" || os.Args[2] == "--tracking-data-events")
	if tracking {
		d.PacketFunc = traceTrackingPacket
		d.IdentityData.DisplayName = "TrackerNative"
		if os.Args[2] == "--tracking-data-events" {
			d.IdentityData.DisplayName = "TrackerDataNative"
		}
	}
	if len(os.Args) == 3 && (os.Args[2] == "--creative-inventory-check" || os.Args[2] == "--survival-creative-check") {
		d.IdentityData.DisplayName = "CreativeNative"
		if os.Args[2] == "--survival-creative-check" {
			d.IdentityData.DisplayName = "SurvivalNative"
		}
		d.PacketFunc = creativeItems.observe
	}
	if len(os.Args) == 3 && os.Args[2] == "--pick-events" {
		d.IdentityData.DisplayName = "HoldNative"
		d.PacketFunc = pickActors.observe
	}
	if len(os.Args) == 3 && os.Args[2] == "--pick-mutation" {
		d.IdentityData.DisplayName = "MutateNative"
	}
	if len(os.Args) == 3 && os.Args[2] == "--actor-pick-check" {
		d.IdentityData.DisplayName = "ActorProbe"
		d.PacketFunc = pickActors.observe
	}
	if len(os.Args) == 3 && os.Args[2] == "--pick-check" {
		d.IdentityData.DisplayName = "PickBedrock"
	}
	if len(os.Args) == 3 && os.Args[2] == "--connection-probe" {
		d.IdentityData.DisplayName = "ConnectionNative"
		d.Protocol = proposedProtocol{minecraft.DefaultProtocol}
	}
	if len(os.Args) == 3 && os.Args[2] == "--packet-edits" {
		d.IdentityData.DisplayName = "PacketNative"
		ordered = newWireReader(packet.IDPlaySound, packet.IDStopSound)
		d.PacketFunc = ordered.capture
	}
	if modelMode {
		d.IdentityData.DisplayName = "ModelNative"
		if os.Args[2] == "--model-snapshot" {
			d.IdentityData.DisplayName = "ModelSnapshot"
		}
		if os.Args[2] == "--model-unavailable" {
			d.IdentityData.DisplayName = "ModelUnavailable"
		}
		ordered = newWireReader(packet.IDAddActor, packet.IDSetActorData, packet.IDMoveActorAbsolute, packet.IDRemoveActor)
		d.PacketFunc = func(h packet.Header, body []byte, src, dst net.Addr) {
			actors.observe(h, body, src, dst)
			ordered.capture(h, body, src, dst)
		}
	}
	if len(os.Args) == 3 && os.Args[2] == "--forms-check" {
		d.IdentityData.DisplayName = "FormBedrock"
	}
	if len(os.Args) == 3 && (os.Args[2] == "--particle-check" || os.Args[2] == "--particle-command-check") {
		ordered = newWireReader(packet.IDLevelEvent, packet.IDSpawnParticleEffect)
		d.PacketFunc = ordered.capture
	}
	if tracking {
		fmt.Fprintf(os.Stderr, "TRACK Bedrock=%d %s DialContext\n", protocol.CurrentProtocol, os.Args[2])
	}
	c, err := loginprofile.DialContext(ctx, d, "local-evaluation", os.Args[1])
	if err != nil {
		return fmt.Errorf("dial: %w", err)
	}
	defer c.Close()
	c.SetReadDeadline(time.Now().Add(15 * time.Second))
	if tracking {
		fmt.Fprintln(os.Stderr, "TRACK DoSpawn")
	}
	if err = c.DoSpawn(); err != nil {
		return fmt.Errorf("spawn: %w", err)
	}
	if iceCaves {
		return ice.check(c)
	}
	if tradeMap {
		return checkTradeMap(c, d.IdentityData.DisplayName, &inventory)
	}
	if treasureMap {
		return checkTreasureMap(c, d.IdentityData.DisplayName, &inventory)
	}
	if len(os.Args) == 3 && os.Args[2] == "--no-pack" {
		if count := len(c.ResourcePacks()); count != 0 {
			return fmt.Errorf("expected no Bedrock packs, received %d", count)
		}
		fmt.Printf("PASS Bedrock %d spawned without a pack\n", protocol.CurrentProtocol)
		return nil
	}
	if survival {
		return survivalProbe(c)
	}
	if sectionFill {
		return section.check(c)
	}
	if operatorCheck {
		return observeOperator(c, os.Args[2])
	}
	if reconnect || watchEnd || travel {
		return observeReconnect(c, watchEnd, travel)
	}
	g := c.GameData()
	if inventory.frames != nil {
		inventory.attach(c)
	}
	ordered.packetSource = c
	fmt.Printf("SPAWN id=%d position=%v hashed=%v\n", g.EntityRuntimeID, g.PlayerPosition, g.UseBlockNetworkIDHashes)
	if len(os.Args) == 3 {
		switch os.Args[2] {
		case "--arrow-events":
			return observeArrowEvents(&ordered, os.Stdout)
		case "--winter-events":
			return observeWinterEvents(&ordered)
		case "--winter-live", "--winter-late":
			return checkWinterViews(c)
		case "--storage-inventory", "--storage-click-deny", "--storage-mutate", "--storage-drop-deny", "--storage-race":
			return checkStorageInventory(&inventory, os.Args[2])
		case "--drag-allow", "--drag-veto", "--drag-edit":
			return checkCursorDrag(&inventory, os.Args[2])
		case "--farm-play":
			return checkFarmPlay(&inventory)
		case "--craft-allow", "--craft-veto", "--craft-prep-veto", "--craft-edit", "--craft-table", "--craft-slab", "--craft-snow":
			return checkManualCraft(&inventory, os.Args[2])
		}
	}
	if len(os.Args) == 3 && (os.Args[2] == "--close-inventory" || os.Args[2] == "--close-mutate") {
		return checkInventoryClose(&inventory, os.Args[2] == "--close-mutate")
	}
	if len(os.Args) == 3 {
		switch os.Args[2] {
		case "--use-deny", "--use-input-deny", "--use-mutate", "--use-allow", "--eat-deny", "--eat-allow":
			return checkItemUseEvents(&inventory, os.Args[2])
		}
	}
	if len(os.Args) == 3 && (os.Args[2] == "--destroy-deny" || os.Args[2] == "--destroy-mutate" || os.Args[2] == "--destroy-allow") {
		return checkCreativeDestroy(&inventory, os.Args[2])
	}
	if len(os.Args) == 3 && os.Args[2] == "--click-cursor" {
		return checkClickCursor(&inventory)
	}
	if len(os.Args) == 3 && (os.Args[2] == "--click-events" || os.Args[2] == "--click-mutation") {
		return checkInventoryEvents(&inventory, os.Args[2] == "--click-mutation", false)
	}
	if len(os.Args) == 3 && (os.Args[2] == "--legacy-inventory" || os.Args[2] == "--legacy-drop-veto" || os.Args[2] == "--legacy-held-veto") {
		return checkLegacyInventory(&inventory, os.Args[2] == "--legacy-drop-veto", os.Args[2] == "--legacy-held-veto")
	}
	if len(os.Args) == 3 && (os.Args[2] == "--inventory-events" || os.Args[2] == "--inventory-mutate" || os.Args[2] == "--inventory-drop-event") {
		if g.PlayerGameMode != packet.GameTypeSurvival {
			return fmt.Errorf("inventory event test must join in Survival, got %d", g.PlayerGameMode)
		}
		return checkInventoryEvents(&inventory, os.Args[2] == "--inventory-mutate", os.Args[2] == "--inventory-drop-event")
	}
	if len(os.Args) == 3 && (os.Args[2] == "--inventory-requests" || os.Args[2] == "--inventory-creative" || os.Args[2] == "--inventory-spectator") {
		want := int32(packet.GameTypeSurvival)
		if os.Args[2] == "--inventory-creative" {
			want = packet.GameTypeCreative
		} else if os.Args[2] == "--inventory-spectator" {
			want = packet.GameTypeSpectator
		}
		if g.PlayerGameMode != want {
			return fmt.Errorf("inventory test mode=%d expected=%d", g.PlayerGameMode, want)
		}
		return checkInventoryRequests(&inventory, os.Args[2] == "--inventory-spectator")
	}
	if len(os.Args) == 3 && os.Args[2] == "--creative-flow" {
		return checkCreativeFlow(c, &creativeItems)
	}
	if len(os.Args) == 3 && (os.Args[2] == "--creative-deny" || os.Args[2] == "--creative-mutate") {
		return checkCreativeEvents(c, &creativeItems, os.Args[2] == "--creative-mutate")
	}
	if tracking {
		fmt.Fprintln(os.Stderr, "TRACK callback")
		return checkTrackingEvents(c, os.Args[2] == "--tracking-data-events")
	}
	if len(os.Args) == 3 && (os.Args[2] == "--creative-inventory-check" || os.Args[2] == "--survival-creative-check") {
		return checkCreativeInventory(c, &creativeItems, os.Args[2] == "--creative-inventory-check")
	}
	if len(os.Args) == 3 && (os.Args[2] == "--pick-events" || os.Args[2] == "--pick-mutation") {
		return checkPickEvents(c, &pickActors, os.Args[2] == "--pick-mutation")
	}
	if len(os.Args) == 3 && os.Args[2] == "--actor-pick-check" {
		return checkActorPicking(c, &pickActors)
	}
	if len(os.Args) == 3 && os.Args[2] == "--pick-check" {
		return checkPicking(c)
	}
	if len(os.Args) == 3 && os.Args[2] == "--connection-probe" {
		fmt.Printf("PASS: changed proposal %d reached current play through native connection hooks; request=%d login=%d settings=%d\n", protocol.CurrentProtocol-1, packet.IDRequestNetworkSettings, packet.IDLogin, packet.IDNetworkSettings)
		return nil
	}
	if len(os.Args) == 3 && os.Args[2] == "--packet-edits" {
		return checkPacketEdits(&ordered)
	}
	if modelMode {
		if err := actors.check(os.Args[2] != "--model-unavailable"); err != nil {
			return err
		}
		if os.Args[2] == "--model-unavailable" {
			return checkUnavailableModel(c)
		}
		return checkModels(&ordered, os.Args[2] == "--model-snapshot")
	}
	if len(os.Args) == 3 && os.Args[2] == "--forms-check" {
		return checkForms(c)
	}
	if len(os.Args) == 3 && os.Args[2] == "--particle-check" {
		return checkParticles(&ordered)
	}
	if len(os.Args) == 3 && os.Args[2] == "--particle-command-check" {
		if err := checkParticles(&ordered); err != nil {
			return err
		}
		return checkParticleCommands(&ordered)
	}

	if len(os.Args) == 3 && os.Args[2] == "--sound-check" {
		play, worldPlay, stops := false, false, 0
		for n := 0; n < 4096 && !(play && worldPlay && stops == 2); n++ {
			pk, e := c.ReadPacket()
			if e != nil {
				return e
			}
			switch v := pk.(type) {
			case *packet.PlaySound:
				if v.SoundName != "sculith.demo_tone" || v.LoopCount != -1 || v.BypassListenerRangeCheck {
					return fmt.Errorf("unexpected shared sound: %#v", v)
				}
				switch {
				case v.Position == (mgl32.Vec3{-1.25, -60.5, 3.875}) && v.Volume == 2.5 && v.Pitch == .75:
					play = true
				case v.Position == (mgl32.Vec3{1.125, -60.25, 4.5}) && v.Volume == .625 && v.Pitch == 1.25:
					worldPlay = true
				default:
					return fmt.Errorf("unexpected shared sound parameters: %#v", v)
				}
			case *packet.StopSound:
				if v.SoundName != "sculith.demo_tone" || v.StopAll || v.StopMusicLegacy {
					return fmt.Errorf("unexpected named stop: %#v", v)
				}
				stops++
			}
		}
		if !play || !worldPlay || stops != 2 {
			return fmt.Errorf("missing sound dispatch: player=%v world=%v stops=%d", play, worldPlay, stops)
		}
		fmt.Println("PASS: Rust Wasm player and world sound dispatch and named stops")
		return nil
	}

	if len(os.Args) >= 4 && (os.Args[2] == "--pack-output" || os.Args[2] == "--encrypted-fixture") {
		packs := c.ResourcePacks()
		if len(packs) != 1 {
			return fmt.Errorf("expected one shared pack, received %d", len(packs))
		}
		data := make([]byte, packs[0].Len())
		if n, err := packs[0].ReadAt(data, 0); err != nil || n != len(data) {
			return fmt.Errorf("read shared archive: %d bytes, %v", n, err)
		}
		if os.Args[2] == "--encrypted-fixture" {
			return checkEncryptedFixture(data, packs[0].UUID().String(), packs[0].ContentKey(), os.Args[3])
		}
		if err := os.WriteFile(os.Args[3], data, 0600); err != nil {
			return err
		}
		fmt.Printf("PASS: received shared Bedrock archive id=%s version=%s bytes=%d sha256=%x\n", packs[0].UUID(), packs[0].Version(), len(data), sha256.Sum256(data))
		return nil
	}
	time.Sleep(1200 * time.Millisecond)
	registry := world.NewBlockRegistry()
	registry.Finalize()
	name := func(id uint32) string {
		if g.UseBlockNetworkIDHashes {
			var ok bool
			id, ok = registry.HashToRuntimeID(id)
			if !ok {
				return fmt.Sprintf("unknown-hash:%d", id)
			}
		}
		n, _, ok := registry.RuntimeIDToState(id)
		if !ok {
			return fmt.Sprintf("unknown-id:%d", id)
		}
		return n
	}
	write := func(p packet.Packet) error {
		if e := c.WritePacket(p); e != nil {
			return e
		}
		return c.Flush()
	}
	wait := func(stage string, accept func(packet.Packet) bool) error {
		c.SetReadDeadline(time.Now().Add(6 * time.Second))
		for n := 0; n < 4096; n++ {
			p, e := c.ReadPacket()
			if e != nil {
				return fmt.Errorf("%s: %w", stage, e)
			}
			if n < 14 {
				fmt.Printf("OBSERVE %s %T\n", stage, p)
			}
			if accept(p) {
				return nil
			}
		}
		return fmt.Errorf("%s exceeded packet budget", stage)
	}
	pick := protocol.BlockPos{2, -60, 2}
	if len(os.Args) > 2 && os.Args[2] == "--read-persisted" {
		pick = protocol.BlockPos{3, -60, 2}
	}
	if err = write(&packet.BlockPickRequest{Position: pick, HotBarSlot: 0}); err != nil {
		return err
	}
	var held protocol.ItemInstance
	err = wait("pick Java diamond marker", func(p packet.Packet) bool {
		switch v := p.(type) {
		case *packet.InventoryContent:
			if v.WindowID == 0 && len(v.Content) > 0 && v.Content[0].Stack.Count > 0 {
				held = v.Content[0]
				return true
			}
		case *packet.InventorySlot:
			if v.WindowID == 0 && v.Slot == 0 && v.NewItem.Stack.Count > 0 {
				held = v.NewItem
				return true
			}
		}
		return false
	})
	if err != nil {
		return err
	}
	var itemName string
	for _, v := range g.Items {
		if int32(v.RuntimeID) == held.Stack.NetworkID {
			itemName = v.Name
		}
	}
	fmt.Printf("PICK item=%s id=%d count=%d stack=%d\n", itemName, held.Stack.NetworkID, held.Stack.Count, held.StackNetworkID)
	if itemName != "minecraft:diamond_block" {
		return fmt.Errorf("marker item mismatch: %s", itemName)
	}
	if len(os.Args) > 2 && os.Args[2] == "--read-persisted" {
		fmt.Println("PASS: native client read server-saved diamond marker", pick)
		return nil
	}
	for index, mode := range []string{"standalone", "embedded", "predicted-held", "embedded-journal"} {
		target := protocol.BlockPos{2 + int32(index%2), -60, 3 + int32(index/2)}
		base := protocol.BlockPos{target[0], -61, target[2]}
		data := protocol.UseItemTransactionData{ActionType: protocol.UseItemActionClickBlock, BlockPosition: base, BlockFace: 1, HotBarSlot: 0, HeldItem: held, Position: g.PlayerPosition, ClickedPosition: mgl32.Vec3{.5, 1, .5}}
		if mode == "predicted-held" {
			data.HeldItem.StackNetworkID = -7
		}
		if mode == "embedded-journal" {
			data.Actions = []protocol.InventoryAction{{SourceType: protocol.InventoryActionSourceContainer, WindowID: protocol.Option(int8(0)), InventorySlot: 0, OldItem: held, NewItem: held}}
		}
		var request packet.Packet = &packet.InventoryTransaction{TransactionData: &data}
		if mode == "embedded" || mode == "embedded-journal" {
			request = &packet.PlayerAuthInput{Position: g.PlayerPosition, InputMode: packet.InputModeMouse, PlayMode: packet.PlayModeScreen, InteractionModel: packet.InteractionModelCrosshair, Tick: uint64(index + 1), InputData: protocol.NewInputFlagsFromIDs(packet.InputFlagCount, []int32{packet.InputFlagPerformItemInteraction}), ItemInteractionData: protocol.Option(data), CameraOrientation: mgl32.Vec3{0, 0, 1}}
		}
		if err = write(request); err != nil {
			return err
		}
		if err = wait(mode+" place", func(p packet.Packet) bool {
			v, ok := p.(*packet.UpdateBlock)
			return ok && v.Position == target && name(v.NewBlockRuntimeID) == "minecraft:diamond_block"
		}); err != nil {
			return err
		}
		fmt.Println("PLACED", mode, target)
		for _, a := range []int32{protocol.PlayerActionStartBreak, protocol.PlayerActionPredictDestroyBlock} {
			if err = write(&packet.PlayerAction{EntityRuntimeID: g.EntityRuntimeID, ActionType: a, BlockPosition: target, ResultPosition: target, BlockFace: 1}); err != nil {
				return err
			}
		}
		if err = wait(mode+" break", func(p packet.Packet) bool {
			v, ok := p.(*packet.UpdateBlock)
			return ok && v.Position == target && name(v.NewBlockRuntimeID) == "minecraft:air"
		}); err != nil {
			return err
		}
		fmt.Println("BROKE", mode, target)
		time.Sleep(150 * time.Millisecond)
	}
	target := protocol.BlockPos{3, -60, 2}
	if err = write(&packet.InventoryTransaction{TransactionData: &protocol.UseItemTransactionData{ActionType: protocol.UseItemActionClickBlock, BlockPosition: protocol.BlockPos{3, -61, 2}, BlockFace: 1, HotBarSlot: 0, HeldItem: held, Position: g.PlayerPosition, ClickedPosition: mgl32.Vec3{.5, 1, .5}}}); err != nil {
		return err
	}
	if err = wait("persistent marker place", func(p packet.Packet) bool {
		v, ok := p.(*packet.UpdateBlock)
		return ok && v.Position == target && name(v.NewBlockRuntimeID) == "minecraft:diamond_block"
	}); err != nil {
		return err
	}
	fmt.Println("PASS: imported Java marker, four native building paths, new persistence marker", target)
	return nil
}
func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, "FAIL:", err)
		os.Exit(1)
	}
}
