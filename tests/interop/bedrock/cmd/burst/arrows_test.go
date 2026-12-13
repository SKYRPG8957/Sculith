package main

import (
	"slices"
	"testing"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func TestArrowReceipts(t *testing.T) {
	r := run{markerX: -30, markerY: -60, markerZ: -16, arrowWave: 2, results: make([]playerResult, 2)}
	add := func(i int, id uint64, x float32, kind string) {
		r.recordArrow(&r.results[i].arrows, &packet.AddActor{
			EntityRuntimeID: id, EntityType: kind, Position: mgl32.Vec3{x, -55, -11.5},
		})
	}
	for i := range r.results {
		add(i, 99, -23.5, "minecraft:arrow")
		add(i, 98, -21.5, "minecraft:pig")
		add(i, 10, -21.5, "arrow")
	}
	if r.arrowReceipts().Identical {
		t.Fatal("incomplete wave passed")
	}
	add(0, 7, -21.5, "minecraft:arrow")
	add(1, 8, -21.5, "minecraft:arrow")
	if got := r.arrowReceipts(); got.Complete != 2 || got.Identical || got.IDs != nil {
		t.Fatalf("different IDs: %+v", got)
	}
	r.results[1].arrows = childArrows{}
	add(1, 7, -21.5, "minecraft:arrow")
	add(1, 10, -21.5, "minecraft:arrow")
	if got := r.arrowReceipts(); got.Order != nil || !got.Identical || !slices.Equal(got.IDs, []uint64{7, 10}) {
		t.Fatalf("same IDs, different order: %+v", got)
	}
	r.results[1].arrows = childArrows{}
	add(1, 10, -21.5, "arrow")
	add(1, 7, -21.5, "arrow")
	if got := r.arrowReceipts(); !got.Identical || !slices.Equal(got.Order, []uint64{10, 7}) || !slices.Equal(got.IDs, []uint64{7, 10}) {
		t.Fatalf("same IDs in matching order: %+v", got)
	}
	for _, id := range []uint64{0, 10, 11} {
		add(1, id, -21.5, "arrow")
	}
	got := r.arrowReceipts()
	if got.Identical || got.Order != nil || got.Zero != 1 || got.Duplicates != 1 || got.Overflow != 1 || len(r.results[1].arrows.ids) != 2 {
		t.Fatalf("invalid wave: %+v", got)
	}
}
