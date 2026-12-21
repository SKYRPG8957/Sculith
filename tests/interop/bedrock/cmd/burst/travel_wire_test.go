package main

import (
	"bytes"
	"testing"
	"time"

	"sculith-interop/internal/wireorder"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func captureTerrain(c *travelClient, pk packet.Packet) {
	var body bytes.Buffer
	pk.Marshal(protocol.NewWriter(&body, 0))
	c.capture(packet.Header{PacketID: pk.ID()}, body.Bytes(), nil, nil)
}

func TestTravelRejectsIncompleteCapture(t *testing.T) {
	c := &travelClient{terrain: wireorder.New(32, 8<<20)}
	pub := &packet.NetworkChunkPublisherUpdate{Radius: 256}
	captureTerrain(c, pub)
	// The byte limit must apply even when plenty of slots remain.
	body := make([]byte, 1<<20)
	for range 17 {
		c.capture(packet.Header{PacketID: packet.IDLevelChunk}, body, nil, nil)
	}
	if _, err := c.wireOrder(pub); err == nil {
		t.Fatal("reported a valid publisher after losing a column")
	}
}

func TestTravelPublisherControlsNewFrontier(t *testing.T) {
	pub := &packet.NetworkChunkPublisherUpdate{Position: protocol.BlockPos{24, 64, 8}, Radius: 128}
	pos := protocol.ChunkPos{9, 0}
	col := &packet.LevelChunk{Position: pos, SubChunkCount: 1, RawPayload: testFloor}
	for _, tc := range []struct {
		name        string
		wire, reads []packet.Packet
		visible     bool
	}{
		{"deferred publisher", []packet.Packet{pub, col}, []packet.Packet{col, pub}, true},
		{"premature column", []packet.Packet{col, pub}, []packet.Packet{pub, col}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s := nearbyFixture()
			s.cfg.DropOutsidePublisher = true
			c := &travelClient{terrain: wireorder.New(2, 256)}
			for _, p := range tc.wire {
				captureTerrain(c, p)
			}
			other := &packet.NetworkStackLatency{}
			if pk, err := c.wireOrder(other); err != nil || pk != other {
				t.Fatalf("unrelated packet %T %v", pk, err)
			}
			for _, decoded := range tc.reads {
				pk, err := c.wireOrder(decoded)
				if err != nil {
					t.Fatal(err)
				}
				switch v := pk.(type) {
				case *packet.NetworkChunkPublisherUpdate:
					s.lastPublisherPos = v.Position
					s.lastPublisherRadius = v.Radius
				case *packet.LevelChunk:
					s.handleLevelChunk(v, time.Now())
				default:
					t.Fatalf("unexpected packet %T", pk)
				}
			}
			if s.visibleFloor(pos) != tc.visible {
				t.Fatalf("frontier visible=%t, want %t", s.visibleFloor(pos), tc.visible)
			}
		})
	}
}

func TestTravelCacheReplyStaysBehindColumn(t *testing.T) {
	c := &travelClient{terrain: wireorder.New(2, 256)}
	col := &packet.LevelChunk{Position: protocol.ChunkPos{-4, 2}, SubChunkCount: 1, CacheEnabled: true, BlobHashes: []uint64{31, 44}}
	reply := &packet.ClientCacheMissResponse{Blobs: []protocol.CacheBlob{{Hash: 31, Payload: testFloor}, {Hash: 44, Payload: []byte{1}}}}
	captureTerrain(c, col)
	captureTerrain(c, reply)
	s := nearbyFixture()
	pk, err := c.wireOrder(reply)
	if err != nil || pk.ID() != col.ID() {
		t.Fatalf("column %T %v", pk, err)
	}
	if _, miss := s.handleLevelChunk(pk.(*packet.LevelChunk), time.Now()); len(miss) != 2 || s.visibleFloor(col.Position) {
		t.Fatalf("unexpected cache state before reply, misses %v", miss)
	}
	pk, err = c.wireOrder(col)
	if err != nil || pk.ID() != reply.ID() {
		t.Fatalf("reply %T %v", pk, err)
	}
	s.handleMissResponse(pk.(*packet.ClientCacheMissResponse), time.Now())
	if !s.visibleFloor(col.Position) {
		t.Fatal("cache reply did not complete the column")
	}
	if _, err = c.wireOrder(col); err == nil {
		t.Fatal("replayed a consumed frame")
	}
}
