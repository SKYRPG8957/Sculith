package main

import "time"

type motionGap struct {
	DurationMS     float64  `json:"duration_ms"`
	EndAfterPlayMS float64  `json:"end_after_play_start_ms"`
	Boundary       string   `json:"boundary"`
	InputGapMS     *float64 `json:"matched_input_spacing_ms,omitempty"`
	Changes        int      `json:"unmatched_changes"`
	Children       int      `json:"new_arrows"`
	FirstArrowMS   float64  `json:"first_arrow_ms,omitempty"`
	LastArrowMS    float64  `json:"last_arrow_ms,omitempty"`
}

type viewerGap struct {
	motionGap
	Viewer int `json:"viewer"`
	Peer   int `json:"peer"`
}

// Keep the input-matching gate independent of the raw position stream.
// A coalesced update can move a peer without matching any recorded input.
type motionWindow struct {
	last, input, firstArrow, lastArrow time.Time
	changes, arrows                    int
}

func (w *motionWindow) arrow(now time.Time) {
	if w.arrows == 0 {
		w.firstArrow = now
	}
	w.lastArrow = now
	w.arrows++
}

func (w *motionWindow) observe(g *motionGap, start, now, input time.Time, end bool) {
	prev := w.last
	boundary := "between_updates"
	if prev.IsZero() {
		prev = start
		boundary = "play_start"
	}
	if end {
		boundary = "play_end"
	}
	duration := ms(now.Sub(prev))
	if duration > g.DurationMS {
		*g = motionGap{DurationMS: duration, EndAfterPlayMS: ms(now.Sub(start)), Boundary: boundary,
			Changes: w.changes, Children: w.arrows}
		if w.arrows != 0 {
			g.FirstArrowMS = ms(w.firstArrow.Sub(start))
			g.LastArrowMS = ms(w.lastArrow.Sub(start))
		}
		if !w.input.IsZero() && !input.IsZero() {
			spacing := ms(input.Sub(w.input))
			g.InputGapMS = &spacing
		}
	}
	*w = motionWindow{last: now, input: input}
}
