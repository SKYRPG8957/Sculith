package main

import (
	"bufio"
	"bytes"
	"compress/zlib"
	"math"
	"sync/atomic"
	"testing"
	"time"
)

func TestWalkStaysInBoundsAndCanBeMatched(t *testing.T) {
	seen := make(map[point]bool)
	last := point{}
	for i := 1; i <= 180*20; i++ {
		p := offset(i)
		d := p.sub(last)
		if p == (point{}) || seen[p] || math.Hypot(float64(d.x), float64(d.z)) > 0.18*unit {
			t.Fatalf("invalid input %d at %v", i, p)
		}
		for _, bot := range []int{0, 99} {
			sent := origin(bot).add(p)
			if received := quantized(sent.bytes()); received != sent {
				t.Fatalf("position rounded in transit at step %d", i)
			}
		}
		seen[p] = true
		last = p
	}
}

func TestFrameBoundsAndInflaterReuse(t *testing.T) {
	payload := append([]byte{47}, bytes.Repeat([]byte{8}, 300)...)
	var packed bytes.Buffer
	writer := zlib.NewWriter(&packed)
	if _, err := writer.Write(payload); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	packet := func(length int) []byte {
		body := append(vi(nil, length), packed.Bytes()...)
		return append(vi(nil, len(body)), body...)
	}
	stream := append(packet(len(payload)), packet(len(payload))...)
	w := wire{reader: bufio.NewReader(bytes.NewReader(stream)), compressed: true}
	for i := 0; i < 2; i++ {
		id, d, _, err := w.read()
		if err != nil || id != 47 || !bytes.Equal(d, payload[1:]) {
			t.Fatalf("frame %d did not round trip, id=%d err=%v", i, id, err)
		}
	}
	for _, invalid := range [][]byte{
		{0}, vi(nil, 1<<21), packet(limit + 1), packet(len(payload) - 1), packet(len(payload) + 1),
	} {
		bad := wire{reader: bufio.NewReader(bytes.NewReader(invalid)), compressed: true}
		if _, _, _, err := bad.read(); err == nil {
			t.Fatalf("accepted invalid frame of %d bytes", len(invalid))
		}
	}
}

func TestPercentileRetainsLongPauses(t *testing.T) {
	var a, b hist
	for range 94 {
		a.add(250001)
	}
	for range 6 {
		b.add(int64(3 * time.Second))
	}
	a.merge(&b)
	if a.n != 100 || a.percentile(94) != 0.5 || a.percentile(95) != 3000 || a.overflow != 6 {
		t.Fatal(a.report())
	}
}

func TestMovementDoesNotCreditOtherEndpoints(t *testing.T) {
	original := steps
	t.Cleanup(func() { steps = original })
	steps = map[point]int{offset(1): 1, offset(2): 2}
	source := &client{target: origin(1), times: make([]atomic.Int64, 3)}
	source.times[1].Store(100)
	source.times[2].Store(200)
	c := &client{roster: map[int]*client{1: source}}
	p := &peer{pos: source.target}
	c.update(1, p, source.target.add(offset(2)), 300)
	c.update(1, p, source.target.add(offset(2)), 301)
	c.update(1, p, source.target.add(offset(1)), 302)
	c.update(1, p, source.target.add(offset(3)), 303)
	if c.lag.n != 1 || c.lag.max != 100 || p.last != 2 || c.duplicates != 1 || c.order != 1 || c.unmatched != 1 {
		t.Fatal("duplicate, unmatched, or reordered input counted as a delivery")
	}
}

func TestInvalidMovementPaths(t *testing.T) {
	c := &client{seen: map[int]*peer{3: {}}}
	for _, item := range []struct {
		kind int
		body data
	}{
		{36, data{3, 1, 0}}, {36, data{3, 0}}, {55, data{3, 4, 0}}, {56, data{3, 0, 0}}, {129, data{3, 0}},
	} {
		if err := c.motion(item.kind, item.body, 10); err == nil {
			t.Fatalf("accepted short motion %d", item.kind)
		}
	}
}
