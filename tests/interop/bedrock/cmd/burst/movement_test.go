package main

import (
	"math"
	"testing"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func TestSpawnWaitsForAuthoritativePosition(t *testing.T) {
	for _, y := range []float32{32767, 32768, 32769.62, float32(math.Inf(1)), float32(math.NaN())} {
		if resolvedSpawn(mgl32.Vec3{.5, y, .5}) {
			t.Fatalf("accepted unresolved Y %v", y)
		}
	}
	if !resolvedSpawn(mgl32.Vec3{.5, -58.37999, .5}) || !resolvedSpawn(mgl32.Vec3{}) {
		t.Fatal("valid spawn ignored")
	}
}

func TestMotionUsesViewerIDsAndPartialCoordinates(t *testing.T) {
	p := peerTracker{name: "Load007"}
	p.add(&packet.AddPlayer{Username: "Load008", EntityRuntimeID: 1}, true)
	if p.moved(&packet.MovePlayer{EntityRuntimeID: 1, Position: mgl32.Vec3{1, 60, 2}}) {
		t.Fatal("another player's movement was sampled")
	}
	p.add(&packet.AddPlayer{Username: p.name, EntityRuntimeID: 9, Position: mgl32.Vec3{1, 60, 2}}, true)
	if p.moved(&packet.MoveActorDelta{EntityRuntimeID: 9, PositionY: protocol.Option(float32(12))}) {
		t.Fatal("vertical update counted as horizontal movement")
	}
	if p.moved(&packet.MoveActorAbsolute{EntityRuntimeID: 1, Position: mgl32.Vec3{4, 60, 4}}) {
		t.Fatal("non-peer affected sample")
	}
	delta := &packet.MoveActorDelta{EntityRuntimeID: 9, PositionX: protocol.Option(float32(0))}
	if !p.moved(delta) || p.pos[0] != 0 || p.pos[2] != 2 || p.moved(delta) {
		t.Fatal("omitted coordinate was lost or a repeated coordinate was counted twice")
	}
	if p.moved(&packet.MovePlayer{EntityRuntimeID: 9, Mode: packet.MoveModeTeleport, Position: mgl32.Vec3{2, 60, 7}}) {
		t.Fatal("teleport counted as motion")
	}
	if !p.moved(&packet.MoveActorDelta{EntityRuntimeID: 9, PositionZ: protocol.Option(float32(8))}) || p.pos[0] != 2 || p.pos[2] != 8 {
		t.Fatal("delta did not use last position")
	}
	p.add(&packet.AddPlayer{Username: p.name, EntityRuntimeID: 12}, false)
	if p.listed || p.moved(&packet.MovePlayer{EntityRuntimeID: 9, Position: mgl32.Vec3{1, 60, 2}}) {
		t.Fatal("replaced actor was still tracked")
	}
	if !p.moved(&packet.MoveActorAbsolute{EntityRuntimeID: 12, Position: mgl32.Vec3{1, 60, 2}}) {
		t.Fatal("absolute update was not tracked")
	}
}

func TestWalkInputStartsAtSpawnAndTracksSteps(t *testing.T) {
	origin := mgl32.Vec3{.5, 65.62, -12}
	for _, index := range []int{0, 7, 99} {
		previous := origin
		for tick := uint64(0); tick <= 100; tick++ {
			input := packet.PlayerAuthInput{Position: origin, Tick: tick, CameraOrientation: mgl32.Vec3{0, 0, 1}}
			walkInput(&input, previous, index, tick == 1)
			if input.Delta != input.Position.Sub(previous) || input.Delta[1] != 0 || input.Delta.Len() > .091 ||
				!input.InputData.Load(packet.InputFlagVerticalCollision) || input.InputData.Load(packet.InputFlagHandledTeleport) != (tick == 1) {
				t.Fatalf("inconsistent step %d at tick %d: %+v", index, tick, input)
			}
			if tick == 0 {
				if input.Position != origin || input.CameraOrientation != (mgl32.Vec3{0, 0, 1}) || input.InputData.Load(packet.InputFlagUp) {
					t.Fatalf("nonzero initial displacement or invalid look direction: %+v", input)
				}
			} else if !input.InputData.Load(packet.InputFlagUp) || input.MoveVector != (mgl32.Vec2{0, 1}) || input.RawMoveVector != input.MoveVector ||
				input.CameraOrientation != input.Delta.Normalize() || input.HeadYaw != input.Yaw || input.InteractYaw != input.Yaw {
				t.Fatalf("controls do not track step %d at tick %d", index, tick)
			}
			previous = input.Position
		}
	}
}
