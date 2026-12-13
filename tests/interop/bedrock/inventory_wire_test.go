package main

import (
	"bytes"
	"testing"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func captureInventory(c *inventoryClient, pk packet.Packet) {
	var body bytes.Buffer
	pk.Marshal(protocol.NewWriter(&body, 0))
	c.capture(packet.Header{PacketID: pk.ID()}, body.Bytes(), nil, nil)
}

func TestInventoryWireOrder(t *testing.T) {
	reply := &packet.ItemStackResponse{Responses: []protocol.ItemStackResponse{{RequestID: -4}}}
	contents := &packet.InventoryContent{WindowID: 0, Content: make([]protocol.ItemInstance, 36)}
	cursor := &packet.InventorySlot{WindowID: 124, Slot: 0}
	for _, tc := range []struct {
		name  string
		wire  []packet.Packet
		reads []packet.Packet
	}{
		{"deferred reply", []packet.Packet{reply, contents, cursor}, []packet.Packet{contents, reply, cursor}},
		{"early contents stay early", []packet.Packet{contents, reply, cursor}, []packet.Packet{reply, cursor, contents}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			c := &inventoryClient{frames: make(chan inventoryFrame, 3)}
			for _, pk := range tc.wire {
				captureInventory(c, pk)
			}
			other := &packet.NetworkStackLatency{}
			if got, err := c.wireOrder(other); err != nil || got != other {
				t.Fatalf("unrelated packet changed: %T %v", got, err)
			}
			for i, decoded := range tc.reads {
				got, err := c.wireOrder(decoded)
				if err != nil || got.ID() != tc.wire[i].ID() {
					t.Fatalf("frame %d: got %T %v, want %T", i, got, err, tc.wire[i])
				}
				switch v := got.(type) {
				case *packet.ItemStackResponse:
					if len(v.Responses) != 1 || v.Responses[0].RequestID != -4 {
						t.Fatalf("wrong request: %+v", v.Responses)
					}
				case *packet.InventoryContent:
					if v.WindowID != 0 || len(v.Content) != 36 {
						t.Fatal("wrong inventory")
					}
				case *packet.InventorySlot:
					if v.WindowID != 124 || v.Slot != 0 {
						t.Fatal("wrong cursor")
					}
				}
			}
			if _, err := c.wireOrder(reply); err == nil {
				t.Fatal("accepted a response without a corresponding frame")
			}
		})
	}
}

func TestInventoryCaptureFailsClosed(t *testing.T) {
	pk := &packet.InventoryContent{}
	for _, body := range [][]byte{nil, make([]byte, (64<<10)+1)} {
		c := &inventoryClient{frames: make(chan inventoryFrame, 1)}
		c.capture(packet.Header{PacketID: pk.ID()}, body, nil, nil)
		if _, err := c.wireOrder(pk); err == nil {
			t.Fatal("accepted invalid contents")
		}
	}
	c := &inventoryClient{frames: make(chan inventoryFrame, 1)}
	captureInventory(c, pk)
	captureInventory(c, pk)
	if _, err := c.wireOrder(pk); err == nil {
		t.Fatal("overflow lost a correction silently")
	}
}
