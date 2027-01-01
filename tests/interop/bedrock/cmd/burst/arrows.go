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
	order      []uint64
	duplicates int
	zero       int
	overflow   int
	delivery   arrowDelivery
}

// One constant-size record per viewer, even when the wave is incomplete.
// Times are relative to playStart, just like the two motion gap measurements.
type arrowDelivery struct {
	Viewer            int     `json:"viewer"`
	ViewerID          uint64  `json:"viewer_runtime_id"`
	Count             int     `json:"count"`
	FirstMS           float64 `json:"first_ms"`
	LastMS            float64 `json:"last_ms"`
	MaxGapMS          float64 `json:"max_gap_ms"`
	GapBeforeID       uint64  `json:"gap_before_id,omitempty"`
	GapAfterID        uint64  `json:"gap_after_id,omitempty"`
	PeerChanges       int     `json:"peer_changes"`
	LongestRun        int     `json:"longest_uninterrupted_run"`
	previous          uint64
	changes, atChange int
}

// Snapshot counters only on an actual child spawn. An update before the
// first or after the last arrow is not interleaved with this delivery.
func (d *arrowDelivery) peerMoved() {
	if d.Count > 0 {
		d.changes++
		d.atChange = d.Count
	}
}

func (d *arrowDelivery) receive(viewer int, viewerID, id uint64, elapsed float64) {
	if d.Count == 0 {
		d.Viewer, d.ViewerID, d.FirstMS = viewer, viewerID, elapsed
	} else if gap := elapsed - d.LastMS; gap > d.MaxGapMS {
		d.MaxGapMS, d.GapBeforeID, d.GapAfterID = gap, d.previous, id
	}
	d.previous, d.LastMS = id, elapsed
	d.Count++
	d.PeerChanges = d.changes
	d.LongestRun = max(d.LongestRun, d.Count-d.atChange)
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
		a.order = make([]uint64, 0, r.arrowWave)
	}
	a.ids[id] = struct{}{}
	a.order = append(a.order, id)
}

type receiptSummary struct {
	Deliveries []arrowDelivery `json:"arrivals,omitempty"`
	Expected   int             `json:"expected_per_viewer"`
	Complete   int             `json:"complete_viewers"`
	Identical  bool            `json:"identical_ids"`
	Zero       int             `json:"zero_ids"`
	Duplicates int             `json:"duplicates"`
	Overflow   int             `json:"overflow"`
	IDs        []uint64        `json:"common_runtime_ids,omitempty"`
	Order      []uint64        `json:"common_arrival_order,omitempty"`
}

func (r *run) arrowReceipts() receiptSummary {
	out := receiptSummary{Expected: r.arrowWave, Identical: len(r.results) != 0}
	for i := range r.results {
		a := &r.results[i].arrows
		if a.delivery.Count != 0 {
			out.Deliveries = append(out.Deliveries, a.delivery)
		}
		out.Zero += a.zero
		out.Duplicates += a.duplicates
		out.Overflow += a.overflow
		if len(a.ids) != r.arrowWave || a.zero+a.duplicates+a.overflow != 0 {
			out.Identical = false
			continue
		}
		out.Complete++
		if i == 0 {
			out.Order = a.order
			out.IDs = slices.Clone(a.order)
			slices.Sort(out.IDs)
			continue
		}
		if !slices.Equal(a.order, out.Order) {
			out.Order = nil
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
		out.Order = nil
	}
	return out
}
