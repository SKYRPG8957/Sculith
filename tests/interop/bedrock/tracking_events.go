package main

import (
	"fmt"
	"net"
	"os"
	"time"

	"github.com/df-mc/go-nethernet"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// Record handshake milestones while they happen. The harness may time out
// before DoSpawn returns. A client write does not establish server receipt.
var trackingPackets = map[uint32]string{
	packet.IDRequestNetworkSettings:      "send RequestNetworkSettings",
	packet.IDNetworkSettings:             "recv NetworkSettings",
	packet.IDLogin:                       "send Login",
	packet.IDServerToClientHandshake:     "recv ServerToClientHandshake",
	packet.IDClientToServerHandshake:     "send ClientToServerHandshake",
	packet.IDPlayStatus:                  "recv PlayStatus",
	packet.IDResourcePacksInfo:           "recv ResourcePacksInfo",
	packet.IDResourcePackClientResponse:  "send ResourcePackClientResponse",
	packet.IDResourcePackDataInfo:        "recv ResourcePackDataInfo",
	packet.IDResourcePackStack:           "recv ResourcePackStack",
	packet.IDStartGame:                   "recv StartGame",
	packet.IDRequestChunkRadius:          "send RequestChunkRadius",
	packet.IDChunkRadiusUpdated:          "recv ChunkRadiusUpdated",
	packet.IDSetLocalPlayerAsInitialised: "send SetLocalPlayerAsInitialised",
	packet.IDDisconnect:                  "Disconnect",
}

func traceTrackingPacket(h packet.Header, _ []byte, src, _ net.Addr) {
	if h.PacketID == packet.IDRequestNetworkSettings {
		if local, ok := src.(*nethernet.Addr); ok && local.SelectedCandidate != nil {
			if ip := net.ParseIP(local.SelectedCandidate.Address); ip != nil {
				fmt.Fprintf(os.Stderr, "TRACK ICE local_loopback=%t\n", ip.IsLoopback())
			}
		}
	}
	if stage := trackingPackets[h.PacketID]; stage != "" {
		fmt.Fprintln(os.Stderr, "TRACK", stage)
	}
}

func checkTrackingEvents(c *minecraft.Conn, motion bool) error {
	const barrier = int64(0x121314151617181)
	const trigger = int64(0x212223242526272)
	removed := false
	var near int64
	c.SetReadDeadline(time.Now().Add(6 * time.Second))
	for n := 0; n < 4096; n++ {
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("tracker callback failed to finish: %w", err)
		}
		switch v := pk.(type) {
		case *packet.RemoveActor:
			if motion && (near == 0 || v.EntityUniqueID != near) {
				continue
			}
			removed = true
			if err := c.WritePacket(&packet.NetworkStackLatency{Timestamp: barrier}); err != nil {
				return err
			}
			if err := c.Flush(); err != nil {
				return err
			}
		case *packet.AddActor:
			if (v.EntityType == "minecraft:pig" || v.EntityType == "pig") && v.Position.X() < 6 {
				if !motion {
					return fmt.Errorf("cancelled mob spawn reached the client")
				}
				near = v.EntityUniqueID
				if err := c.WritePacket(&packet.NetworkStackLatency{Timestamp: trigger}); err != nil {
					return err
				}
				if err := c.Flush(); err != nil {
					return err
				}
			}
		case *packet.SetActorMotion:
			if motion && v.EntityRuntimeID == uint64(near) {
				return fmt.Errorf("cancelled mob motion reached the client")
			}
		case *packet.NetworkStackLatency:
			if removed && v.Timestamp == barrier && !v.NeedsResponse {
				fmt.Println("PASS: outgoing tracking callback removed the mob; packet cancelled; transport still responds")
				return nil
			}
		}
	}
	return fmt.Errorf("tracker callback exceeded packet budget")
}
