package main

import (
	"fmt"
	"math"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// Inline columns are checked on receipt. For cached columns keep only the
// bottom hash and reuse the travel client's existing all-hashes barrier.
type floorSource struct {
	cached bool
	hash   uint64
}

func hasOverworldFloor(data []byte) bool {
	// Sculith sends v9 subchunks with a layer count and signed section Y.
	return len(data) >= 8 && data[0] == 9 && data[1] > 0 && int8(data[2]) == -4
}

func (s *travelState) trackFloor(p *packet.LevelChunk, published bool) {
	// A replacement header supersedes any old result at this position.
	delete(s.floors, p.Position)
	if _, requestMode := p.SubChunkLimit.Value(); !published || requestMode || p.SubChunkCount == 0 {
		return
	}
	if p.CacheEnabled {
		// One hash per section, then the biome hash.
		if uint64(len(p.BlobHashes)) == uint64(p.SubChunkCount)+1 {
			s.floors[p.Position] = floorSource{cached: true, hash: p.BlobHashes[0]}
		}
	} else if hasOverworldFloor(p.RawPayload) {
		s.floors[p.Position] = floorSource{}
	}
}

func (s *travelState) visibleFloor(pos protocol.ChunkPos) bool {
	src, ok := s.floors[pos]
	if !ok || !s.hasPublisher || s.unresolvedColumns[pos] != nil {
		return false
	}
	dx := float64(pos[0])*16 + 8 - float64(s.lastPublisherPos[0])
	dz := float64(pos[1])*16 + 8 - float64(s.lastPublisherPos[2])
	if math.Hypot(dx, dz) > float64(s.lastPublisherRadius) {
		return false
	}
	return !src.cached || hasOverworldFloor(s.blobs[src.hash])
}

type nearbyReport struct {
	Samples        int        `json:"moving_samples"`
	CenterGaps     int        `json:"missing_center_samples"`
	InnerGaps      int        `json:"missing_3x3_samples"`
	Gaps           int        `json:"missing_5x5_samples"`
	FirstGap       *nearbyGap `json:"first_gap,omitempty"`
	SettledMissing int        `json:"settled_missing_columns"`
}

type nearbyGap struct {
	Tick      uint64            `json:"input_tick"`
	Center    protocol.ChunkPos `json:"player_chunk"`
	Missing   protocol.ChunkPos `json:"missing_chunk"`
	Publisher protocol.BlockPos `json:"publisher"`
	Radius    uint32            `json:"publisher_radius"`
}

// The caller holds the travel lock. All three windows must see the same
// publisher and cache state, even when a reply arrives during a sample.
func (s *travelState) nearbyMissing(tick uint64, moving *nearbyReport) int {
	center := chunkOfPos(s.pos)
	missing := 0
	inner, underfoot := false, false
	for dx := int32(-2); dx <= 2; dx++ {
		for dz := int32(-2); dz <= 2; dz++ {
			pos := protocol.ChunkPos{center[0] + dx, center[1] + dz}
			if s.visibleFloor(pos) {
				continue
			}
			missing++
			underfoot = underfoot || pos == center
			inner = inner || (dx >= -1 && dx <= 1 && dz >= -1 && dz <= 1)
			if moving != nil && moving.FirstGap == nil {
				moving.FirstGap = &nearbyGap{Tick: tick, Center: center, Missing: pos, Publisher: s.lastPublisherPos, Radius: s.lastPublisherRadius}
			}
		}
	}
	if moving != nil {
		moving.Samples++
		if missing > 0 {
			moving.Gaps++
		}
		if inner {
			moving.InnerGaps++
		}
		if underfoot {
			moving.CenterGaps++
		}
	}
	return missing
}

func (r *travelReport) checkNearby() error {
	if r.ReaderError != "" {
		return fmt.Errorf("travel reader closed: %s", r.ReaderError)
	}
	if len(r.Legs) != 3 {
		return fmt.Errorf("expected spawn and two travel legs")
	}
	for _, leg := range r.Legs[1:] {
		n := leg.Nearby
		if n == nil || n.Samples == 0 {
			return fmt.Errorf("%s: no travel samples", leg.Leg)
		}
		if n.Gaps > 0 || n.SettledMissing > 0 || leg.Rubberbands > 0 || leg.UnresolvedBlobCount > 0 || leg.UnresolvedChunkCount > 0 {
			first := ""
			if gap := n.FirstGap; gap != nil {
				first = fmt.Sprintf(", first gap at tick %d, center %v, missing %v, publisher %v radius %d",
					gap.Tick, gap.Center, gap.Missing, gap.Publisher, gap.Radius)
			}
			return fmt.Errorf("%s: 5x5 gaps in %d/%d moving samples, %d columns missing at rest, %d unresolved columns, %d pending blobs, %d corrections%s", leg.Leg, n.Gaps, n.Samples, n.SettledMissing, leg.UnresolvedChunkCount, leg.UnresolvedBlobCount, leg.Rubberbands, first)
		}
	}
	return nil
}
