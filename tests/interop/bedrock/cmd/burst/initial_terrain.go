package main

import (
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

const (
	maxTerrainViewers   = 8
	maxTerrainPositions = 8
)

// These flags describe the client's ReadPacket order, not server send times.
// A zero value in the map still means that the column was received.
const (
	beforePlay uint8 = 1 << iota
	beforeViewChange
)

type terrainView struct {
	Center     protocol.ChunkPos `json:"center"`
	Radius     uint32            `json:"radius_blocks"`
	DuringPlay bool              `json:"during_play"`
}

type initialTerrain struct {
	seen          map[protocol.ChunkPos]uint8
	first, change *terrainView
	updates       int
}

func (t *initialTerrain) publisher(p *packet.NetworkChunkPublisherUpdate, playing bool) {
	t.updates++
	if t.change != nil {
		return
	}
	center := protocol.ChunkPos{p.Position[0] >> 4, p.Position[2] >> 4}
	if t.first == nil {
		t.first = &terrainView{center, p.Radius, playing}
	} else if t.first.Center != center || t.first.Radius != p.Radius {
		t.change = &terrainView{center, p.Radius, playing}
	}
}

func (t *initialTerrain) receive(pos protocol.ChunkPos, playing bool) {
	var flags uint8
	if !playing {
		flags |= beforePlay
	}
	if t.change == nil {
		flags |= beforeViewChange
	}
	// Retain earlier receipts when a position is sent again after a move.
	t.seen[pos] |= flags
}

type initialTerrainSample struct {
	Viewer               int                 `json:"viewer"`
	InitialCenter        protocol.ChunkPos   `json:"initial_center"`
	MissingCount         int                 `json:"missing_count"`
	MissingPositions     []protocol.ChunkPos `json:"missing_positions"`
	ReceivedBeforePlay   int                 `json:"received_before_play"`
	PublisherUpdates     int                 `json:"publisher_updates"`
	FirstPublisher       *terrainView        `json:"first_publisher,omitempty"`
	FirstViewChange      *terrainView        `json:"first_view_change,omitempty"`
	ReceivedBeforeChange *int                `json:"received_before_first_view_change,omitempty"`
}

// Resolve the circle once the reader finishes. Respawn may have supplied the
// actual spawn centre after some LevelChunk packets were already received.
func (t initialTerrain) coverage(viewer int, spawn protocol.ChunkPos) initialTerrainSample {
	const radius = int32(16)
	s := initialTerrainSample{Viewer: viewer, InitialCenter: spawn, PublisherUpdates: t.updates,
		FirstPublisher: t.first, FirstViewChange: t.change}
	beforeChange := 0
	for dx := -radius; dx <= radius; dx++ {
		for dz := -radius; dz <= radius; dz++ {
			if dx*dx+dz*dz > radius*radius {
				continue
			}
			pos := protocol.ChunkPos{spawn[0] + dx, spawn[1] + dz}
			flags, ok := t.seen[pos]
			if !ok {
				s.MissingCount++
				if len(s.MissingPositions) < maxTerrainPositions {
					s.MissingPositions = append(s.MissingPositions, pos)
				}
				continue
			}
			if flags&beforePlay != 0 {
				s.ReceivedBeforePlay++
			}
			if flags&beforeViewChange != 0 {
				beforeChange++
			}
		}
	}
	if t.change != nil {
		s.ReceivedBeforeChange = &beforeChange
	}
	return s
}

func addInitialTerrainCoverage(report map[string]interface{}, players []playerResult) {
	complete, worst := 0, 0
	var samples []initialTerrainSample
	for i := range players {
		p := &players[i]
		if !p.Survived || p.ChunkRadius != 16 {
			continue
		}
		s := &p.InitialTerrain
		worst = max(worst, s.MissingCount)
		if s.MissingCount == 0 {
			complete++
		} else if len(samples) < maxTerrainViewers {
			samples = append(samples, *s)
		}
	}
	report["initial_terrain_coverage"] = map[string]int{
		"viewers_receiving_every_position": complete,
		"maximum_missing_positions":        worst,
		"expected_positions_per_viewer":    (initialTerrain{}).coverage(0, protocol.ChunkPos{}).MissingCount,
	}
	if len(samples) > 0 {
		report["initial_terrain_missing_samples"] = samples
	}
}
