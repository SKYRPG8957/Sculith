package main

import (
	"math"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// BDS may initially announce the spawn-search sentinel at Y=32767. The
// negotiated spawn is sent later in Respawn, with the player's eye offset.
func resolvedSpawn(pos mgl32.Vec3) bool {
	for _, axis := range pos {
		if math.IsInf(float64(axis), 0) || math.IsNaN(float64(axis)) {
			return false
		}
	}
	return pos[1] < 32767 && pos[1] > -32767
}

// A runtime ID belongs to the observing connection. A different client can
// receive a different ID for the same player.
type peerTracker struct {
	name    string
	id      uint64
	pos     mgl32.Vec3
	present bool
	listed  bool
}

func (p *peerTracker) add(player *packet.AddPlayer, listed bool) {
	if player.Username == p.name {
		p.id, p.pos, p.present, p.listed = player.EntityRuntimeID, player.Position, true, listed
	} else if p.present && p.id == player.EntityRuntimeID {
		p.present = false
	}
}

// Return true once per horizontal change. Delta fields are optional absolute
// coordinates. A reset updates the reference position without measuring it.
func (p *peerTracker) moved(pk packet.Packet) bool {
	if !p.present {
		return false
	}
	before := p.pos
	switch v := pk.(type) {
	case *packet.MovePlayer:
		if v.EntityRuntimeID != p.id {
			return false
		}
		p.pos = v.Position
		if v.Mode != packet.MoveModeNormal {
			return false
		}
	case *packet.MoveActorAbsolute:
		if v.EntityRuntimeID != p.id {
			return false
		}
		p.pos = v.Position
		if v.Flags&packet.MoveFlagTeleport != 0 {
			return false
		}
	case *packet.MoveActorDelta:
		if v.EntityRuntimeID != p.id {
			return false
		}
		if x, ok := v.PositionX.Value(); ok {
			p.pos[0] = x
		}
		if z, ok := v.PositionZ.Value(); ok {
			p.pos[2] = z
		}
	default:
		return false
	}
	return before[0] != p.pos[0] || before[2] != p.pos[2]
}
