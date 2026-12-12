package main

import (
	"testing"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
)

func TestInitialTerrainMatchesBedrockPublisher(t *testing.T) {
	spawn := protocol.ChunkPos{-23, 5}
	// Half-widths in columns at each Z offset for the 256-block publisher.
	width := [...]int32{16, 15, 15, 15, 15, 15, 14, 14, 13, 13, 12, 11, 10, 9, 7, 5, 0}
	seen := make(map[protocol.ChunkPos]struct{})
	for dz, w := range width {
		for dx := -w; dx <= w; dx++ {
			seen[protocol.ChunkPos{spawn[0] + dx, spawn[1] + int32(dz)}] = struct{}{}
			seen[protocol.ChunkPos{spawn[0] + dx, spawn[1] - int32(dz)}] = struct{}{}
		}
	}
	if len(seen) != 797 || missingInitialTerrain(nil, spawn) != len(seen) {
		t.Fatalf("publisher has %d positions, probe expects %d", len(seen), missingInitialTerrain(nil, spawn))
	}
	if missing := missingInitialTerrain(seen, spawn); missing != 0 {
		t.Fatalf("complete circle reported %d missing columns", missing)
	}
	// An extra column outside the circle cannot replace a missing boundary column.
	delete(seen, protocol.ChunkPos{spawn[0] + 16, spawn[1]})
	seen[protocol.ChunkPos{spawn[0] + 16, spawn[1] + 1}] = struct{}{}
	if missing := missingInitialTerrain(seen, spawn); missing != 1 {
		t.Fatalf("missing boundary column reported as %d missing", missing)
	}
}
