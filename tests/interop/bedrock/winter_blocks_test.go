package main

import (
	"testing"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
)

func TestWinterLayersAreScopedToOneSection(t *testing.T) {
	var disabled *winterEdits
	origin := protocol.BlockPos{-32, 96, -16}
	disabled.observe(origin, 0, 4)
	w := winterEdits{column: protocol.ChunkPos{-2, -1}}
	for _, pos := range []protocol.BlockPos{
		{-33, 96, -16}, {-32, 96, 0}, {-32, 95, -16}, {-32, 112, -16},
		{-29, 104, -12}, // Index 2115 is the first unused cell.
	} {
		w.observe(pos, 0, 5)
	}
	w.observe(origin, 2, 3)
	w.observe(origin, 1, 0)
	if w.received != 0 {
		t.Fatalf("unexpected edits %d", w.received)
	}
	w.observe(origin, 1, 43)
	w.observe(origin, 0, 21)
	w.observe(origin, 0, 42)
	last := protocol.BlockPos{-30, 104, -12}
	w.observe(last, 0, 14)
	if w.received != 3 || w.blocks[0] != [2]uint32{42, 43} || w.blocks[2114] != [2]uint32{14, 0} {
		t.Fatalf("received=%d first=%v last=%v", w.received, w.blocks[0], w.blocks[2114])
	}
}
