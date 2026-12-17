package main

import (
	"math"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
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

// Start each path at the negotiated origin even when players have different
// phases. Derive the reported step from the last position sent on the wire.
func walkInput(input *packet.PlayerAuthInput, last mgl32.Vec3, index int, teleport bool) {
	t, x, z := float64(input.Tick), float64(index)/4, float64(index)/8
	input.Position[0] += float32(.75 * (math.Sin(t/10+x) - math.Sin(x)))
	input.Position[2] += float32(.60 * (math.Sin(t/12+z) - math.Sin(z)))
	delta := input.Position.Sub(last)
	ids := []int32{packet.InputFlagVerticalCollision}
	if delta.LenSqr() > 0 {
		yaw := float32(math.Atan2(-float64(delta[0]), float64(delta[2])) * 180 / math.Pi)
		input.Yaw, input.HeadYaw, input.InteractYaw = yaw, yaw, yaw
		input.MoveVector, input.RawMoveVector = mgl32.Vec2{0, 1}, mgl32.Vec2{0, 1}
		input.CameraOrientation = delta.Normalize()
		ids = append(ids, packet.InputFlagUp)
	}
	if teleport {
		ids = append(ids, packet.InputFlagHandledTeleport)
	}
	input.Delta = delta
	input.InputData = protocol.NewInputFlagsFromIDs(packet.InputFlagCount, ids)
}
