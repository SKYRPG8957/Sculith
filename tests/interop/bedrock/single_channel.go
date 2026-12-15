package main

import (
	"context"
	"encoding/binary"
	"fmt"
	"io"
	"net"
	"net/http"
	"strings"

	"github.com/pion/webrtc/v4"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// The regular NetherNet dialer always opens both channels. Negotiate a
// loopback peer directly to prove the server replies on the reliable stream
// before an optional stream exists.
func singleChannel(ctx context.Context, api *webrtc.API, base string) error {
	peer, err := api.NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		return err
	}
	defer peer.Close()
	reliable, err := peer.CreateDataChannel("ReliableDataChannel", nil)
	if err != nil {
		return err
	}
	ready := make(chan struct{})
	reply := make(chan []byte, 1)
	reliable.OnOpen(func() { close(ready) })
	reliable.OnMessage(func(msg webrtc.DataChannelMessage) {
		select {
		case reply <- msg.Data:
		default:
		}
	})
	offer, err := peer.CreateOffer(nil)
	if err != nil {
		return err
	}
	gathered := webrtc.GatheringCompletePromise(peer)
	if err := peer.SetLocalDescription(offer); err != nil {
		return err
	}
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-gathered:
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, base+"/v1/join/1", strings.NewReader(peer.LocalDescription().SDP))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/sdp")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return fmt.Errorf("single-channel offer returned %s", resp.Status)
	}
	answer, err := io.ReadAll(io.LimitReader(resp.Body, 128*1024))
	if err != nil {
		return err
	}
	if err = peer.SetRemoteDescription(webrtc.SessionDescription{Type: webrtc.SDPTypeAnswer, SDP: string(answer)}); err != nil {
		return err
	}
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-ready:
	}
	// One segment, one uncompressed Bedrock packet.
	payload := binary.AppendUvarint(nil, packet.IDRequestNetworkSettings)
	payload = binary.BigEndian.AppendUint32(payload, protocol.CurrentProtocol)
	segment := binary.AppendUvarint([]byte{0}, uint64(len(payload)))
	if err = reliable.Send(append(segment, payload...)); err != nil {
		return err
	}
	select {
	case <-ctx.Done():
		return fmt.Errorf("waiting for NetworkSettings: %w", ctx.Err())
	case msg := <-reply:
		if len(msg) < 3 || msg[0] != 0 {
			return fmt.Errorf("expected a single NetherNet segment")
		}
		length, n := binary.Uvarint(msg[1:])
		if n <= 0 || length != uint64(len(msg)-1-n) {
			return fmt.Errorf("invalid Bedrock batch length")
		}
		id, n := binary.Uvarint(msg[n+1:])
		if n <= 0 || id != packet.IDNetworkSettings || uint64(n) >= length {
			return fmt.Errorf("expected NetworkSettings, got %d", id)
		}
	}
	fmt.Printf("PASS Bedrock %d negotiated with one reliable channel\n", protocol.CurrentProtocol)
	return nil
}

func loopbackOnly(ip net.IP) bool { return ip.IsLoopback() }
