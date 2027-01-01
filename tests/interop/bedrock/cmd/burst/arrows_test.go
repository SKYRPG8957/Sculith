package main

import (
	"slices"
	"testing"

	"github.com/go-gl/mathgl/mgl32"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func TestPeerChangesInsideArrowDelivery(t *testing.T) {
	var d arrowDelivery
	d.peerMoved()
	d.receive(1, 20, 40, 10)
	d.receive(1, 20, 41, 11)
	d.peerMoved()
	d.peerMoved()
	if d.PeerChanges != 0 || d.LongestRun != 2 {
		t.Fatalf("updates after the final arrow counted early: %+v", d)
	}
	for i := 0; i < 3; i++ {
		d.receive(1, 20, uint64(42+i), float64(20+i))
	}
	d.peerMoved()
	if d.PeerChanges != 2 || d.LongestRun != 3 || d.Count != 5 || d.MaxGapMS != 9 {
		t.Fatalf("incorrect wave counters: %+v", d)
	}
}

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

func TestArrowDeliverySeparatesViewersAndKeepsIncompleteReceipts(t *testing.T) {
	r := run{arrowWave: 4, results: make([]playerResult, 3)}
	a := &r.results[1].arrows.delivery
	a.receive(1, 38, 920, 101)
	a.receive(1, 38, 922, 150)
	a.receive(1, 38, 911, 171)
	r.results[2].arrows.delivery.receive(2, 57, 920, 199)
	out := r.arrowReceipts()
	if out.Identical || out.Complete != 0 || len(out.Deliveries) != 2 {
		t.Fatalf("arrival timing affected wave validity: %+v", out)
	}
	v := out.Deliveries[0]
	if v.Count != 3 || v.FirstMS != 101 || v.LastMS != 171 || v.MaxGapMS != 49 ||
		v.GapBeforeID != 920 || v.GapAfterID != 922 || v.Viewer != 1 || v.ViewerID != 38 {
		t.Fatalf("wrong inter-arrow pause: %+v", v)
	}
	if v = out.Deliveries[1]; v.Count != 1 || v.FirstMS != v.LastMS || v.MaxGapMS != 0 || v.Viewer != 2 || v.ViewerID != 57 {
		t.Fatalf("first arrow: %+v", v)
	}
}
