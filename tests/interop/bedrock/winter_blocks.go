package main

import (
	"crypto/sha256"
	"encoding/binary"
	"fmt"

	"github.com/df-mc/dragonfly/server/world/chunk"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
)

// The 2259 fixture occupies the beginning of one section in Y, Z, X order.
// Keep the block and the water layer separate even when their updates arrive
// in different packets. None of the expected network IDs (including air) is 0.
type winterSection [2115][2]uint32

func (blocks *winterSection) report(kind string) {
	h := sha256.New()
	var cell [8]byte
	for _, ids := range blocks {
		binary.BigEndian.PutUint32(cell[:4], ids[0])
		binary.BigEndian.PutUint32(cell[4:], ids[1])
		h.Write(cell[:])
	}
	fmt.Printf("WINTER_BLOCKS %s count=%d sha256=%x\n", kind, len(blocks), h.Sum(nil))
}

type winterEdits struct {
	column   protocol.ChunkPos
	blocks   winterSection
	received int
}

func (w *winterEdits) observe(pos protocol.BlockPos, layer uint32, id uint32) {
	if w == nil || layer > 1 || pos[0]>>4 != w.column[0] || pos[2]>>4 != w.column[1] || pos[1] < 96 || pos[1] >= 112 {
		return
	}
	index := (pos[1]-96)*256 + (pos[2]&15)*16 + (pos[0] & 15)
	if index >= int32(len(w.blocks)) || id == 0 {
		return
	}
	if w.blocks[index][layer] == 0 {
		w.received++
		if w.received == 2*len(w.blocks) {
			fmt.Println("WINTER_EDITS_READY")
		}
	}
	w.blocks[index][layer] = id
}

func reportWinterColumn(column *chunk.Chunk) {
	var blocks winterSection
	for index := range blocks {
		x, z, y := uint8(index%16), uint8(index/16%16), int16(96+index/256)
		blocks[index] = [2]uint32{column.Block(x, y, z, 0), column.Block(x, y, z, 1)}
	}
	blocks.report("column")
}
