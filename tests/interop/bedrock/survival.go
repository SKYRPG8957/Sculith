package main

import (
	"fmt"
	"math"
	"os"
	"time"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// The controller builds a platform at Y=100 and teleports this client
// above it. Send eye coordinates and the end velocity for each input.
func survivalProbe(c *minecraft.Conn) error {
	c.SetReadDeadline(time.Now().Add(80 * time.Second))
	self := c.GameData().EntityRuntimeID
	// The controller checks both live players before ending this session.
	done := make(chan struct{})
	go func() {
		var ack [1]byte
		if _, err := os.Stdin.Read(ack[:]); err == nil && ack[0] == 'x' {
			close(done)
		}
		_ = c.Close()
	}()
	var tick uint64
	input := func(pos mgl32.Vec3, speed float32, flags ...int32) error {
		tick++
		p := &packet.PlayerAuthInput{
			Position: pos, Tick: tick, InputMode: packet.InputModeMouse, PlayMode: packet.PlayModeScreen,
			InteractionModel: packet.InteractionModelCrosshair, CameraOrientation: mgl32.Vec3{0, 0, 1},
			InputData: protocol.NewInputFlagsFromIDs(packet.InputFlagCount, flags),
			Delta:     mgl32.Vec3{0, speed, 0},
		}
		if err := c.WritePacket(p); err != nil {
			return err
		}
		return c.Flush()
	}
	fmt.Printf("FALL_READY protocol=%d\n", protocol.CurrentProtocol)
	heights := []int{4, 10, 22}
	trial := 0
	for {
		pk, err := c.ReadPacket()
		if err != nil {
			select {
			case <-done:
				return nil
			default:
				return err
			}
		}
		switch p := pk.(type) {
		case *packet.MovePlayer:
			if p.EntityRuntimeID != self {
				continue
			}
			fmt.Printf("FALL_POS mode=%d xyz=%v\n", p.Mode, p.Position)
			if p.Mode != packet.MoveModeTeleport {
				if trial > 0 {
					return fmt.Errorf("unexpected move mode %d", p.Mode)
				}
				continue
			}
			if err := input(p.Position, 0, packet.InputFlagHandledTeleport); err != nil {
				return err
			}
			if p.Position[0] != 8.5 || p.Position[2] != 8.5 || p.Position[1] < 104 {
				continue
			}
			if trial >= len(heights) {
				return fmt.Errorf("extra teleport to %v", p.Position)
			}
			height := heights[trial]
			if math.Abs(float64(p.Position[1])-(101.62+float64(height))) > .0001 {
				return fmt.Errorf("drop %d height %v", height, p.Position)
			}
			trial++
			pos := p.Position
			dy, speed := float64(height), 0.0
			for dy > 0 {
				time.Sleep(50 * time.Millisecond)
				speed = (speed - .08) * .98
				dy = max(0., dy+speed)
				pos[1] = float32(101.62 + dy)
				if dy == 0 {
					err = input(pos, 0, packet.InputFlagVerticalCollision)
				} else {
					err = input(pos, float32(speed))
				}
				if err != nil {
					return err
				}
			}
			fmt.Printf("LANDED height=%d tick=%d\n", height, tick)
		case *packet.CorrectPlayerMovePrediction:
			if trial > 0 {
				return fmt.Errorf("corrected after drop: %+v", p)
			}
		case *packet.UpdateAttributes:
			if p.EntityRuntimeID != self {
				continue
			}
			var health, food, saturation float32 = -1, -1, -1
			for _, a := range p.Attributes {
				switch a.Name {
				case "minecraft:health":
					health = a.Value
				case "minecraft:player.hunger":
					food = a.Value
				case "minecraft:player.saturation":
					saturation = a.Value
				}
			}
			if health >= 0 {
				fmt.Printf("PLAYER_HEALTH trial=%d value=%g food=%g saturation=%g\n", trial, health, food, saturation)
			}
		}
	}
}
