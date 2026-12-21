package main

import (
	"strings"
	"testing"
	"time"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

var testFloor = []byte{9, 1, 0xfc, 1, 2, 3, 4, 5}

func nearbyFixture() *travelState {
	return &travelState{
		cfg:          travelConfig{RequireNearby: true},
		hasPublisher: true, lastPublisherPos: protocol.BlockPos{8, 64, 8}, lastPublisherRadius: 128, chunkRadius: 8,
		floors: make(map[protocol.ChunkPos]floorSource),
		blobs:  make(map[uint64][]byte), inFlightBlobs: make(map[uint64]time.Time),
		unresolvedColumns:   make(map[protocol.ChunkPos]*pendingColumn),
		rawComplete:         make(map[protocol.ChunkPos]time.Time),
		publisherComplete:   make(map[protocol.ChunkPos]time.Time),
		chunkRadiusComplete: make(map[protocol.ChunkPos]time.Time),
	}
}

func TestNearbyRequiresBottomAndAllHashes(t *testing.T) {
	s := nearbyFixture()
	now := time.Now()
	pos := protocol.ChunkPos{1, 0}
	h := &packet.LevelChunk{Position: pos, CacheEnabled: true, SubChunkCount: 1, BlobHashes: []uint64{8, 9}}
	s.handleLevelChunk(h, now)
	receive := func(hash uint64, payload []byte) {
		s.handleMissResponse(&packet.ClientCacheMissResponse{Blobs: []protocol.CacheBlob{{Hash: hash, Payload: payload}}}, now)
	}
	receive(8, testFloor)
	if s.visibleFloor(pos) {
		t.Fatal("still missing biome")
	}
	receive(9, []byte{1})
	if !s.visibleFloor(pos) {
		t.Fatal("complete column missing")
	}
	h.BlobHashes = []uint64{8, 10}
	s.handleLevelChunk(h, now)
	if s.visibleFloor(pos) {
		t.Fatal("previous header masked replacement")
	}
	receive(10, nil)
	if s.visibleFloor(pos) {
		t.Fatal("empty biome counted as received")
	}
	receive(10, []byte{1})
	if !s.visibleFloor(pos) {
		t.Fatal("late biome did not complete column")
	}
	h.BlobHashes = []uint64{9, 8}
	s.handleLevelChunk(h, now)
	if s.visibleFloor(pos) {
		t.Fatal("invalid bottom hash counted as terrain")
	}
}

func TestNearbyRejectsAdvertisementsAndStaleView(t *testing.T) {
	s := nearbyFixture()
	p := packet.LevelChunk{SubChunkCount: 1, RawPayload: testFloor}
	s.handleLevelChunk(&p, time.Now())
	if !s.visibleFloor(p.Position) {
		t.Fatal("valid inline floor missing")
	}
	s.lastPublisherPos[0] = 512
	if s.visibleFloor(p.Position) {
		t.Fatal("outside current publisher")
	}
	s.lastPublisherPos[0] = 8
	for _, v := range []packet.LevelChunk{
		{RawPayload: testFloor},
		{SubChunkCount: 1, RawPayload: testFloor[:3]},
		{SubChunkCount: 1, RawPayload: testFloor, SubChunkLimit: protocol.Option(int32(2))},
		{SubChunkCount: 1, CacheEnabled: true, BlobHashes: []uint64{1}},
	} {
		s.handleLevelChunk(&p, time.Now())
		s.handleLevelChunk(&v, time.Now())
		if s.visibleFloor(v.Position) {
			t.Fatal("advertisement replaced a valid floor but still counted")
		}
	}
}

func TestNearbyRemembersMovingGapAfterRecovery(t *testing.T) {
	s := nearbyFixture()
	var m nearbyReport
	for x := int32(-2); x <= 2; x++ {
		for z := int32(-2); z <= 2; z++ {
			s.floors[protocol.ChunkPos{x, z}] = floorSource{}
		}
	}
	outer := protocol.ChunkPos{-2, 1}
	delete(s.floors, outer)
	s.nearbyMissing(9, &m)
	s.floors[outer] = floorSource{}
	delete(s.floors, protocol.ChunkPos{})
	s.nearbyMissing(18, &m)
	s.floors[protocol.ChunkPos{}] = floorSource{}
	m.SettledMissing = s.nearbyMissing(0, nil)
	if m.Samples != 2 || m.Gaps != 2 || m.InnerGaps != 1 || m.CenterGaps != 1 || m.FirstGap == nil || m.FirstGap.Tick != 9 || m.FirstGap.Missing != outer || m.SettledMissing != 0 {
		t.Fatalf("unexpected report %+v", m)
	}
	r := travelReport{Legs: []legReport{{}, {Nearby: &m}, {Nearby: &nearbyReport{Samples: 1}}}}
	if err := r.checkNearby(); err == nil || !strings.Contains(err.Error(), "tick 9") || !strings.Contains(err.Error(), "missing [-2 1]") {
		t.Fatalf("lost first moving gap after settling: %v", err)
	}
	r.Legs[1].Nearby = &nearbyReport{Samples: 1}
	if err := r.checkNearby(); err != nil {
		t.Fatal(err)
	}
	r.Legs[2].UnresolvedBlobCount = 1
	if r.checkNearby() == nil {
		t.Fatal("accepted pending cache request")
	}
}

func TestOppositeTravelMeasuresTheForwardSideOfEachTurn(t *testing.T) {
	center := protocol.ChunkPos{-2, -5}
	have := map[protocol.ChunkPos]time.Time{
		{-3, -5}: {},
		{-6, -9}: {},
	}
	for _, pair := range [][2]string{{"east", "west"}, {"southeast", "northwest"}} {
		out := computeCoverage(have, center, 8, pair[0]).Forward
		back := computeCoverage(have, center, 8, pair[1]).Forward
		if out.Expected != back.Expected || out.Missing != out.Expected || back.Missing >= out.Missing {
			t.Fatalf("incorrect forward windows for %v: %v vs %v", pair, out, back)
		}
	}
}
