// Package wireorder reads selected server packets in transport order.
package wireorder

import (
	"bytes"
	"fmt"
	"sync/atomic"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// Between ReadPacket's deferred check and its receive, gophertunnel can
// move the previous packet to its deferred list and return the next one.
// PacketFunc sees both before this handoff. Take one frame per selected read.
type Queue struct {
	frames   chan frame
	limit    int
	bytes    atomic.Int64
	overflow atomic.Bool
}

type frame struct {
	id   uint32
	body []byte
}

var serverPackets = packet.NewServerPool()

const maxPending = 16 << 20

func New(count, maxPacket int) *Queue {
	return &Queue{frames: make(chan frame, count), limit: maxPacket}
}

// Capture receives the dialer's private copy of an inbound packet body.
// Do not block the reader or silently skip a packet under pressure.
func (q *Queue) Capture(id uint32, body []byte) {
	if q.overflow.Load() {
		return
	}
	if len(body) > q.limit || q.bytes.Add(int64(len(body))) > maxPending {
		q.overflow.Store(true)
		return
	}
	select {
	case q.frames <- frame{id, body}:
	default:
		q.overflow.Store(true)
	}
}

func (q *Queue) Next(shield int32) (pk packet.Packet, err error) {
	if q.overflow.Load() {
		return nil, fmt.Errorf("wire capture exceeded its bounds")
	}
	var f frame
	select {
	case f = <-q.frames:
		q.bytes.Add(-int64(len(f.body)))
	default:
		return nil, fmt.Errorf("decoded packet missing from wire capture")
	}
	makePacket := serverPackets[f.id]
	if makePacket == nil {
		return nil, fmt.Errorf("unknown server packet %d", f.id)
	}
	defer func() {
		if cause := recover(); cause != nil {
			pk, err = nil, fmt.Errorf("wire packet %d: %v", f.id, cause)
		}
	}()
	pk = makePacket()
	body := bytes.NewBuffer(f.body)
	pk.Marshal(protocol.NewReader(body, shield, true))
	if body.Len() != 0 {
		return nil, fmt.Errorf("wire packet %d has %d trailing bytes", f.id, body.Len())
	}
	return pk, nil
}
