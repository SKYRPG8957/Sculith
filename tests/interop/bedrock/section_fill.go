package main

import (
	"fmt"
	"net"
	"time"

	"sculith-interop/internal/wireorder"

	"github.com/df-mc/dragonfly/server/world"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

const sectionVolume = 16 * 16 * 16

type sectionProbe struct {
	frames    *wireorder.Queue
	inventory *inventoryClient
}

func sectionPacket(id uint32) bool {
	switch id {
	case packet.IDUpdateBlock, packet.IDUpdateSubChunkBlocks, packet.IDSetPlayerGameType:
		return true
	}
	return false
}

func (s *sectionProbe) configure(d *minecraft.Dialer, beacon bool) {
	if beacon {
		s.inventory = &inventoryClient{frames: newInventoryFrames(128)}
	}
	d.IdentityData.DisplayName = "SectionProbe"
	s.frames = wireorder.New(2*sectionVolume+64, 16<<10)
	d.PacketFunc = func(h packet.Header, body []byte, src, dst net.Addr) {
		if s.inventory != nil {
			s.inventory.capture(h, body, src, dst)
		}
		if sectionPacket(h.PacketID) {
			s.frames.Capture(h.PacketID, body)
		}
	}
}

// Keep each console marker after its block updates even when ReadPacket
// interleaves a deferred packet with the next live packet.
func (s sectionProbe) read(c *minecraft.Conn) (packet.Packet, error) {
	p, err := c.ReadPacket()
	if err == nil && s.inventory != nil {
		// Consume inventory frames from login onwards to keep the beacon
		// replies aligned with the server's wire order.
		p, err = s.inventory.wireOrder(p)
	}
	if err != nil || !sectionPacket(p.ID()) {
		return p, err
	}
	return s.frames.Next(0)
}

func (s sectionProbe) target(c *minecraft.Conn) (protocol.BlockPos, error) {
	// StartGame can contain a provisional spawn. Choose a real column next to
	// the publisher centre and above the flat terrain, away from the player.
	received := make(map[protocol.ChunkPos]bool)
	var neighbour protocol.ChunkPos
	var published bool
	for range 4096 {
		p, err := s.read(c)
		if err != nil {
			return protocol.BlockPos{}, err
		}
		switch v := p.(type) {
		case *packet.NetworkChunkPublisherUpdate:
			published = v.Radius >= 32
			neighbour = protocol.ChunkPos{(v.Position[0] >> 4) - 1, (v.Position[2] >> 4) - 1}
		case *packet.LevelChunk:
			if v.Dimension == 0 && len(v.RawPayload) != 0 {
				received[v.Position] = true
			}
		}
		if published && received[neighbour] {
			return protocol.BlockPos{neighbour[0] << 4, 80, neighbour[1] << 4}, nil
		}
	}
	return protocol.BlockPos{}, fmt.Errorf("missing published neighbour, received %d columns", len(received))
}

func sameSection(pos, origin protocol.BlockPos) bool {
	for i := range pos {
		if pos[i]>>4 != origin[i]>>4 {
			return false
		}
	}
	return true
}

func (s sectionProbe) receive(c *minecraft.Conn, origin protocol.BlockPos, name string, ids [2]uint32, marker int32) error {
	seen := [2]map[protocol.BlockPos]bool{{}, {}}
	var first, last time.Time
	packets := 0
	c.SetReadDeadline(time.Now().Add(35 * time.Second))
	for {
		p, err := s.read(c)
		if err != nil {
			return fmt.Errorf("%s primary=%d extra=%d: %w", name, len(seen[0]), len(seen[1]), err)
		}
		switch v := p.(type) {
		case *packet.UpdateBlock:
			if sameSection(v.Position, origin) {
				return fmt.Errorf("%s unexpected single update at %v layer %d", name, v.Position, v.Layer)
			}
		case *packet.UpdateSubChunkBlocks:
			last = time.Now()
			if packets == 0 {
				first = last
			}
			packets++
			if v.Position != origin || len(v.Blocks)+len(v.Extra) == 0 {
				return fmt.Errorf("%s invalid section %v, want nonempty %v", name, v.Position, origin)
			}
			for layer, entries := range [2][]protocol.BlockChangeEntry{v.Blocks, v.Extra} {
				if len(entries) > 128 {
					return fmt.Errorf("%s packet %d layer %d has %d entries", name, packets, layer, len(entries))
				}
				for _, entry := range entries {
					pos := entry.BlockPos
					if !sameSection(pos, origin) || seen[layer][pos] {
						return fmt.Errorf("%s layer %d duplicate or outside %v: %v", name, layer, origin, pos)
					}
					if entry.BlockRuntimeID != ids[layer] || entry.Flags != 3 ||
						entry.SyncedUpdateEntityUniqueID != 0 || entry.SyncedUpdateType != 0 {
						return fmt.Errorf("%s layer %d want state %d flags=3 no transition, got %+v", name, layer, ids[layer], entry)
					}
					seen[layer][pos] = true
				}
			}
		case *packet.SetPlayerGameType:
			if v.GameType != marker {
				continue
			}
			if len(seen[0]) != sectionVolume || len(seen[1]) != sectionVolume {
				return fmt.Errorf("%s incomplete section primary=%d extra=%d", name, len(seen[0]), len(seen[1]))
			}
			fmt.Printf("SECTION_RECEIVED material=%s primary=%d extra=%d packets=%d receipt_ms=%.3f\n",
				name, len(seen[0]), len(seen[1]), packets, float64(last.Sub(first))/float64(time.Millisecond))
			return nil
		}
	}
}

func (s sectionProbe) check(c *minecraft.Conn) error {
	if s.inventory != nil {
		s.inventory.attach(c)
	}
	c.SetReadDeadline(time.Now().Add(35 * time.Second))
	if err := c.WritePacket(&packet.ServerBoundLoadingScreen{Type: packet.LoadingScreenTypeEnd}); err != nil {
		return err
	}
	if err := c.Flush(); err != nil {
		return err
	}
	origin, err := s.target(c)
	if err != nil {
		return fmt.Errorf("section terrain: %w", err)
	}
	registry := world.NewBlockRegistry()
	registry.Finalize()
	var ids [2]uint32
	for i, name := range []string{"minecraft:stone", "minecraft:air"} {
		id, ok := registry.StateToRuntimeID(name, nil)
		if ok && c.GameData().UseBlockNetworkIDHashes {
			id, ok = registry.RuntimeIDToHash(id)
		}
		if !ok {
			return fmt.Errorf("missing Bedrock state for %s", name)
		}
		ids[i] = id
	}
	fmt.Printf("SECTION_READY protocol=%d x=%d y=%d z=%d\n", protocol.CurrentProtocol, origin[0], origin[1], origin[2])
	if err := s.receive(c, origin, "stone", ids, packet.GameTypeCreative); err != nil {
		return err
	}
	if err := s.receive(c, origin, "air", [2]uint32{ids[1], ids[1]}, packet.GameTypeSurvival); err != nil || s.inventory == nil {
		return err
	}
	return checkBeacon(s.inventory, protocol.BlockPos{origin[0] + 8, origin[1], origin[2] + 8})
}
