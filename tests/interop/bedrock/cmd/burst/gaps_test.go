package main

import (
	"testing"
	"time"
)

func TestUnmatchedChangesDoNotEraseDelayedInputs(t *testing.T) {
	var matched, received motionWindow
	var gap, arrival motionGap
	start := time.Unix(100, 0)
	at := func(n int) time.Time { return start.Add(time.Millisecond * time.Duration(n)) }
	matched.observe(&gap, start, at(40), at(15), false)
	received.observe(&arrival, start, at(40), time.Time{}, false)
	for _, when := range []int{70, 81} {
		matched.arrow(at(when))
		received.arrow(at(when))
	}
	received.observe(&arrival, start, at(155), time.Time{}, false)
	matched.changes++
	matched.arrow(at(191))
	received.arrow(at(191))
	matched.observe(&gap, start, at(340), at(65), false)
	received.observe(&arrival, start, at(340), time.Time{}, false)
	if gap.DurationMS != 300 || gap.Boundary != "between_updates" || gap.Changes != 1 || gap.Children != 3 ||
		gap.FirstArrowMS != 70 || gap.LastArrowMS != 191 || gap.InputGapMS == nil || *gap.InputGapMS != 50 {
		t.Fatalf("input-matched gap: %+v", gap)
	}
	if arrival.DurationMS != 185 || arrival.Children != 1 || arrival.Changes != 0 || arrival.FirstArrowMS != 191 ||
		arrival.LastArrowMS != 191 || arrival.InputGapMS != nil {
		t.Fatalf("position gap: %+v", arrival)
	}
	matched.observe(&gap, start, at(641), time.Time{}, true)
	if gap.DurationMS != 301 || gap.Boundary != "play_end" || gap.InputGapMS != nil || gap.Children != 0 || gap.FirstArrowMS != 0 || gap.Changes != 0 {
		t.Fatalf("old detail escaped the window: %+v", gap)
	}
}

func TestArrivalGapUsesPlayBoundaries(t *testing.T) {
	var window motionWindow
	var gap motionGap
	start := time.Unix(100, 0)
	window.observe(&gap, start, start.Add(time.Second), time.Time{}, false)
	window.observe(&gap, start, start.Add(2*time.Second), time.Time{}, true)
	if gap.Boundary != "play_start" || gap.DurationMS != 1000 || gap.EndAfterPlayMS != 1000 {
		t.Fatalf("first gap: %+v", gap)
	}
	window = motionWindow{}
	window.observe(&gap, start, start.Add(3*time.Second), time.Time{}, true)
	if gap.Boundary != "play_end" || gap.DurationMS != 3000 {
		t.Fatalf("no changes: %+v", gap)
	}
}
