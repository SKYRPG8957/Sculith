package main

import (
	"encoding/json"
	"reflect"
	"testing"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func fullInitialTerrain(spawn protocol.ChunkPos) initialTerrain {
	// Half-widths in columns at each Z offset for the 256-block publisher.
	width := [...]int32{16, 15, 15, 15, 15, 15, 14, 14, 13, 13, 12, 11, 10, 9, 7, 5, 0}
	terrain := initialTerrain{seen: make(map[protocol.ChunkPos]uint8)}
	seen := terrain.seen
	for dz, w := range width {
		for dx := -w; dx <= w; dx++ {
			seen[protocol.ChunkPos{spawn[0] + dx, spawn[1] + int32(dz)}] = 0
			seen[protocol.ChunkPos{spawn[0] + dx, spawn[1] - int32(dz)}] = 0
		}
	}
	return terrain
}

func TestInitialTerrainMatchesBedrockPublisher(t *testing.T) {
	spawn := protocol.ChunkPos{-23, 5}
	terrain := fullInitialTerrain(spawn)
	seen := terrain.seen
	expected := (initialTerrain{}).coverage(0, spawn).MissingCount
	if len(seen) != 797 || expected != len(seen) {
		t.Fatalf("publisher has %d positions, probe expects %d", len(seen), expected)
	}
	if missing := terrain.coverage(0, spawn).MissingCount; missing != 0 {
		t.Fatalf("complete circle reported %d missing columns", missing)
	}
	// An extra column outside the circle cannot replace a missing boundary column.
	delete(seen, protocol.ChunkPos{spawn[0] + 16, spawn[1]})
	seen[protocol.ChunkPos{spawn[0] + 16, spawn[1] + 1}] = 0
	if missing := terrain.coverage(0, spawn).MissingCount; missing != 1 {
		t.Fatalf("missing boundary column reported as %d missing", missing)
	}
}

func TestInitialTerrainRetainsArrivalPhases(t *testing.T) {
	terrain := initialTerrain{seen: make(map[protocol.ChunkPos]uint8)}
	// The reader may receive columns before the spawn position is resolved.
	terrain.receive(protocol.ChunkPos{-2, 3}, false)
	terrain.receive(protocol.ChunkPos{14, 4}, false) // outside the initial circle
	update := &packet.NetworkChunkPublisherUpdate{Position: protocol.BlockPos{-17, 64, 48}, Radius: 256}
	terrain.publisher(update, false)
	update.Position = protocol.BlockPos{-31, 65, 63} // same centre chunk
	terrain.publisher(update, true)
	terrain.receive(protocol.ChunkPos{-1, 3}, true)
	update.Position[0] = -16
	terrain.publisher(update, true)
	terrain.receive(protocol.ChunkPos{-2, 3}, true) // repeated across both boundaries
	terrain.receive(protocol.ChunkPos{-2, 4}, true) // first received after both
	update.Position[0] = -17
	terrain.publisher(update, true)
	got := terrain.coverage(99, protocol.ChunkPos{-2, 3})
	if got.ReceivedBeforePlay != 1 || got.ReceivedBeforeChange == nil || *got.ReceivedBeforeChange != 2 ||
		got.MissingCount != 794 || len(got.MissingPositions) != maxTerrainPositions {
		t.Fatalf("wrong cumulative or phase counts: %+v", got)
	}
	first := terrainView{Center: protocol.ChunkPos{-2, 3}, Radius: 256}
	change := terrainView{Center: protocol.ChunkPos{-1, 3}, Radius: 256, DuringPlay: true}
	if got.PublisherUpdates != 4 || got.FirstPublisher == nil || *got.FirstPublisher != first ||
		got.FirstViewChange == nil || *got.FirstViewChange != change {
		t.Fatalf("publisher history changed: %+v", got)
	}
}

func TestInitialTerrainRadiusChangeBeforeAnyColumns(t *testing.T) {
	var terrain initialTerrain
	update := &packet.NetworkChunkPublisherUpdate{Radius: 256}
	terrain.publisher(update, false)
	if s := terrain.coverage(0, protocol.ChunkPos{}); s.FirstViewChange != nil || s.ReceivedBeforeChange != nil {
		t.Fatal("reported a change before a second view")
	}
	update.Radius = 128
	terrain.publisher(update, false)
	s := terrain.coverage(0, protocol.ChunkPos{})
	if s.FirstViewChange == nil || s.FirstViewChange.Radius != 128 || s.ReceivedBeforeChange == nil || *s.ReceivedBeforeChange != 0 {
		t.Fatalf("zero receipts must be distinguishable from an unchanged view: %+v", s)
	}
}

func TestInitialTerrainFailureSamplesAndLateDelivery(t *testing.T) {
	center := protocol.ChunkPos{-23, 5}
	terrain := fullInitialTerrain(center)
	players := make([]playerResult, 100)
	for i := range players {
		players[i] = playerResult{Survived: true, ChunkRadius: 16, InitialTerrain: terrain.coverage(i, center)}
	}
	left, right := protocol.ChunkPos{-39, 5}, protocol.ChunkPos{-7, 5}
	delete(terrain.seen, right)
	players[7].InitialTerrain = terrain.coverage(7, center)
	delete(terrain.seen, left)
	players[93].InitialTerrain = terrain.coverage(93, center)
	report := make(map[string]interface{})
	addInitialTerrainCoverage(report, players)
	raw, err := json.Marshal(report)
	if err != nil {
		t.Fatal(err)
	}
	// Preserve the original integer-only coverage object, even on failure.
	var wire struct {
		Coverage map[string]int         `json:"initial_terrain_coverage"`
		Samples  []initialTerrainSample `json:"initial_terrain_missing_samples"`
	}
	if err := json.Unmarshal(raw, &wire); err != nil {
		t.Fatal(err)
	}
	want := map[string]int{"viewers_receiving_every_position": 98, "maximum_missing_positions": 2, "expected_positions_per_viewer": 797}
	if !reflect.DeepEqual(wire.Coverage, want) || len(wire.Samples) != 2 ||
		wire.Samples[0].Viewer != 7 || wire.Samples[0].InitialCenter != center || wire.Samples[0].MissingCount != 1 ||
		!reflect.DeepEqual(wire.Samples[0].MissingPositions, []protocol.ChunkPos{right}) ||
		wire.Samples[1].Viewer != 93 || wire.Samples[1].MissingCount != 2 ||
		!reflect.DeepEqual(wire.Samples[1].MissingPositions, []protocol.ChunkPos{left, right}) {
		t.Fatalf("wrong diagnostics: %s", raw)
	}
	terrain.receive(left, true)
	terrain.receive(right, true)
	for _, i := range []int{7, 93} {
		players[i].InitialTerrain = terrain.coverage(i, center)
	}
	report = make(map[string]interface{})
	addInitialTerrainCoverage(report, players)
	want["viewers_receiving_every_position"], want["maximum_missing_positions"] = 100, 0
	if len(report) != 1 || !reflect.DeepEqual(report["initial_terrain_coverage"], want) {
		t.Fatalf("late receipts must restore legacy success output: %+v", report)
	}
}

func TestInitialTerrainSampleLimitsDoNotChangeCounts(t *testing.T) {
	players := make([]playerResult, maxTerrainViewers+3)
	for i := range players {
		players[i] = playerResult{Survived: true, ChunkRadius: 16, InitialTerrain: initialTerrainSample{Viewer: i, MissingCount: 1}}
	}
	players[0].Survived = false
	players[1].ChunkRadius = 8
	players[len(players)-1].InitialTerrain = (initialTerrain{}).coverage(len(players)-1, protocol.ChunkPos{})
	report := make(map[string]interface{})
	addInitialTerrainCoverage(report, players)
	samples := report["initial_terrain_missing_samples"].([]initialTerrainSample)
	if len(samples) != maxTerrainViewers || samples[0].Viewer != 2 ||
		report["initial_terrain_coverage"].(map[string]int)["maximum_missing_positions"] != 797 {
		t.Fatalf("viewer cap affected totals or eligibility: %+v", report)
	}
}
