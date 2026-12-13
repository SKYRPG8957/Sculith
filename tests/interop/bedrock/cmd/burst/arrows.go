package main

import (
	"math"
	"slices"

	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// The reader owns this set until it hands off its sample. Never retain more
// IDs than the requested number, even if the command block fires repeatedly.
type childArrows struct {
	ids        map[uint64]struct{}
	duplicates int
	zero       int
	overflow   int
}

func (r *run) recordArrow(a *childArrows, p *packet.AddActor) {
	if p.EntityType != "minecraft:arrow" && p.EntityType != "arrow" {
		return
	}
	// ArrowWave places the new arrows eight blocks east, five blocks up
	// and four blocks south of the first edit marker. Seeds are two blocks west.
	for i, want := range [3]int{r.markerX + 8, r.markerY + 5, r.markerZ + 4} {
		if math.Floor(float64(p.Position[i])) != float64(want) {
			return
		}
	}
	id := p.EntityRuntimeID
	if id == 0 {
		a.zero++
		return
	}
	if _, ok := a.ids[id]; ok {
		a.duplicates++
		return
	}
	if len(a.ids) >= r.arrowWave {
		a.overflow++
		return
	}
	if a.ids == nil {
		a.ids = make(map[uint64]struct{}, r.arrowWave)
	}
	a.ids[id] = struct{}{}
}

type receiptSummary struct {
	Expected   int      `json:"expected_per_viewer"`
	Complete   int      `json:"complete_viewers"`
	Identical  bool     `json:"identical_ids"`
	Zero       int      `json:"zero_ids"`
	Duplicates int      `json:"duplicates"`
	Overflow   int      `json:"overflow"`
	IDs        []uint64 `json:"common_runtime_ids,omitempty"`
}

func (r *run) arrowReceipts() receiptSummary {
	out := receiptSummary{Expected: r.arrowWave, Identical: len(r.results) != 0}
	for i := range r.results {
		a := &r.results[i].arrows
		out.Zero += a.zero
		out.Duplicates += a.duplicates
		out.Overflow += a.overflow
		if len(a.ids) != r.arrowWave || a.zero+a.duplicates+a.overflow != 0 {
			out.Identical = false
			continue
		}
		out.Complete++
		if i == 0 {
			for id := range a.ids {
				out.IDs = append(out.IDs, id)
			}
			slices.Sort(out.IDs)
			continue
		}
		for _, id := range out.IDs {
			if _, ok := a.ids[id]; !ok {
				out.Identical = false
				break
			}
		}
	}
	if !out.Identical {
		out.IDs = nil
	}
	return out
}
