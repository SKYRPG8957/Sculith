package main

import (
	"bytes"
	"fmt"
	"net"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/df-mc/dragonfly/server/world"
	"github.com/df-mc/dragonfly/server/world/chunk"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

type iceCaveProbe struct {
	definitions chan error
	target      protocol.ChunkPos
	rejoin      bool
}

func (s *iceCaveProbe) configure(d *minecraft.Dialer, args []string) error {
	if len(args) != 0 && len(args) != 2 {
		return fmt.Errorf("usage: --ice-caves [chunk-x chunk-z]")
	}
	s.rejoin = len(args) == 2
	for i, raw := range args {
		n, err := strconv.ParseInt(raw, 10, 32)
		if err != nil {
			return err
		}
		s.target[i] = int32(n)
	}
	d.IdentityData.DisplayName = fmt.Sprintf("IceWire%d", protocol.CurrentProtocol)
	d.IdentityData.Identity = "6698da71-24b4-4af8-9d4c-9f890f5a2af9"
	// Gophertunnel may consume the definition packet during login.
	s.definitions = make(chan error, 1)
	d.PacketFunc = func(h packet.Header, body []byte, _, _ net.Addr) {
		if h.PacketID == packet.IDBiomeDefinitionList {
			select {
			case s.definitions <- checkIceDefinitions(body):
			default:
			}
		}
	}
	return nil
}

func checkIceDefinitions(body []byte) (err error) {
	// The protocol reader reports malformed fields by panicking.
	defer func() {
		if failure := recover(); failure != nil {
			err = fmt.Errorf("invalid BiomeDefinitionList: %v", failure)
		}
	}()
	if len(body) > 1<<20 {
		return fmt.Errorf("oversized BiomeDefinitionList: %d", len(body))
	}
	buf := bytes.NewBuffer(body)
	var list packet.BiomeDefinitionList
	list.Marshal(protocol.NewReader(buf, 0, true))
	if buf.Len() != 0 {
		return fmt.Errorf("BiomeDefinitionList has %d trailing bytes", buf.Len())
	}
	current := protocol.CurrentProtocol == 2259
	const name = "minecraft:ice_caves"
	if slices.Contains(list.StringList, name) != current {
		return fmt.Errorf("unexpected ice_caves availability in biome string table")
	}
	frozen, caves := 0, 0
	for _, biome := range list.BiomeDefinitions {
		if biome.NameIndex < 0 || int(biome.NameIndex) >= len(list.StringList) {
			return fmt.Errorf("invalid biome name index %d", biome.NameIndex)
		}
		switch list.StringList[biome.NameIndex] {
		case "minecraft:frozen_ocean":
			frozen++
		case name:
			caves++
			if _, gen := biome.ChunkGeneration.Value(); biome.BiomeID != -1 || biome.Rain || gen {
				return fmt.Errorf("ice_caves definition id=%d rain=%t generation=%t", biome.BiomeID, biome.Rain, gen)
			}
			var tags []string
			ids, _ := biome.Tags.Value()
			for _, id := range ids {
				if int(id) >= len(list.StringList) {
					return fmt.Errorf("invalid ice_caves tag index %d", id)
				}
				tags = append(tags, list.StringList[id])
			}
			expected := strings.Fields("caves ice_caves frozen overworld monster spawns_cold_variant_farm_animals spawns_cold_variant_frogs no_dirt no_granite hosted_ores intrusive_deposits no_glow_lichen")
			slices.Sort(tags)
			slices.Sort(expected)
			if !slices.Equal(tags, expected) {
				return fmt.Errorf("unexpected ice_caves tags %v", tags)
			}
		}
	}
	if frozen != 1 || (current && caves != 1) || (!current && caves != 0) {
		return fmt.Errorf("unexpected biome counts frozen_ocean=%d ice_caves=%d", frozen, caves)
	}
	fmt.Printf("ICE_CAVES_LIST protocol=%d definitions=%d ice_caves=%d\n", protocol.CurrentProtocol, len(list.BiomeDefinitions), caves)
	return nil
}

// Sample the changed quart cells and their unmodified neighbours. The asymmetric
// shape distinguishes swapped axes from a correct heterogeneous biome palette.
func checkIceColumn(registry world.BlockRegistry, p *packet.LevelChunk, biome uint32) error {
	if _, mode := p.SubChunkLimit.Value(); mode || p.CacheEnabled {
		return fmt.Errorf("expected a full uncached column at %v", p.Position)
	}
	column, err := chunk.NetworkDecode(registry, p.RawPayload, int(p.SubChunkCount), world.Overworld.Range())
	if err != nil {
		return fmt.Errorf("decode %v: %w", p.Position, err)
	}
	for x := uint8(0); x < 16; x++ {
		for z := uint8(0); z < 16; z++ {
			for y := int16(31); y <= 48; y++ {
				want := uint32(1) // The flat fixture starts entirely in plains.
				if x >= 5 && x <= 10 && z >= 9 && z <= 14 && y >= 33 && y <= 38 {
					want = biome
				}
				if got := column.Biome(x, y, z); got != want {
					return fmt.Errorf("column %v local %d,%d,%d: biome %d, want %d", p.Position, x, y, z, got, want)
				}
			}
		}
	}
	if protocol.CurrentProtocol == 2259 {
		reportWinterColumn(column)
	}
	return nil
}

func (s *iceCaveProbe) check(c *minecraft.Conn) error {
	select {
	case err := <-s.definitions:
		if err != nil {
			return err
		}
	case <-time.After(10 * time.Second):
		return fmt.Errorf("missing BiomeDefinitionList")
	}
	expected := uint32(46)
	if protocol.CurrentProtocol == 2259 {
		expected = 196
	}
	registry := world.NewBlockRegistry()
	registry.Finalize()
	c.SetReadDeadline(time.Now().Add(35 * time.Second))
	var edits *winterEdits
	// A column may precede the publisher centre in the deferred login queue.
	early := make(map[protocol.ChunkPos]bool)
	published, ready := s.rejoin, s.rejoin
	// Two updates for each of 2,115 states may arrive as individual packets.
	for range 12288 {
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("ice caves target=%v ready=%t: %w", s.target, ready, err)
		}
		switch p := pk.(type) {
		case *packet.UpdateBlock:
			edits.observe(p.Position, uint32(p.Layer), p.NewBlockRuntimeID)
		case *packet.UpdateSubChunkBlocks:
			for _, change := range p.Blocks {
				edits.observe(change.BlockPos, 0, change.BlockRuntimeID)
			}
			for _, change := range p.Extra {
				edits.observe(change.BlockPos, 1, change.BlockRuntimeID)
			}
		case *packet.NetworkChunkPublisherUpdate:
			if !published && p.Radius > 0 {
				s.target = protocol.ChunkPos{p.Position[0] >> 4, p.Position[2] >> 4}
				published = true
			}
		case *packet.LevelChunk:
			if p.Dimension != 0 || (published && p.Position != s.target) {
				continue
			}
			if ready {
				if !s.rejoin && !p.ClientBiomeUpdate {
					continue // A still-queued initial frame cannot satisfy the live check.
				}
				if edits != nil {
					edits.blocks.report("updates")
				}
				if err := checkIceColumn(registry, p, expected); err != nil {
					return err
				}
				fmt.Printf("PASS ICE_CAVES protocol=%d cx=%d cz=%d biome=%d rejoin=%t update=%t\n",
					protocol.CurrentProtocol, s.target[0], s.target[1], expected, s.rejoin, p.ClientBiomeUpdate)
				return nil
			}
			if err := checkIceColumn(registry, p, 1); err != nil {
				return err
			}
			early[p.Position] = true
		}
		if !ready && published && early[s.target] {
			ready = true
			if protocol.CurrentProtocol == 2259 {
				edits = &winterEdits{column: s.target}
			}
			fmt.Printf("ICE_CAVES_READY protocol=%d cx=%d cz=%d\n", protocol.CurrentProtocol, s.target[0], s.target[1])
		}
	}
	return fmt.Errorf("missing ice caves column %v (published=%t ready=%t)", s.target, published, ready)
}
