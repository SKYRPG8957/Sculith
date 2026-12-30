// Loopback-only protocol 779 comparison client for two isolated offline test worlds.
// Packet tables: assets/java/26_4_packets.json and 26_4_registries.json.
// Login, settings and teleport acknowledgements mirror tests/interop/{shared_resources,
// java_native,teleport_chunks}.py. No external libraries or network services.
package main

import (
	"bufio"
	"bytes"
	"compress/zlib"
	"encoding/binary"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"math"
	"net"
	"os"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const (
	protocol   = 779
	playerType = 161
	unit       = 4096
	tick       = 50 * time.Millisecond
	limit      = 8 << 20
	threshold  = 256
)

var (
	port    = flag.Int("port", 0, "local test port (required)")
	n       = flag.Int("players", 25, "2..100")
	seconds = flag.Int("seconds", 30, "walking duration (2..180 seconds)")
	y       = flag.Int("y", 101, "feet height over a flat test platform")
	view    = flag.Int("view", 4, "advertised client view distance")
	join    = flag.Int("join-ms", 150, "interval between connections (50..2000 ms)")
	zero    = time.Now()
	be      = binary.BigEndian
	fatal   = make(chan error, 101)
)

type object = map[string]any

func emit(m object) {
	if err := json.NewEncoder(os.Stdout).Encode(m); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(2)
	}
}

func now() int64 { return time.Since(zero).Nanoseconds() }

func vi(dst []byte, v int) []byte { return binary.AppendUvarint(dst, uint64(v)) }

func str(dst []byte, s string) []byte { return append(vi(dst, len(s)), s...) }

type data []byte

func (d *data) vi() int {
	if len(*d) > 0 && (*d)[0] < 128 {
		v := (*d)[0]
		*d = (*d)[1:]
		return int(v)
	}
	v, k := binary.Uvarint(*d)
	if k < 1 || k > 5 || v > math.MaxUint32 {
		*d = nil
		return -1
	}
	*d = (*d)[k:]
	return int(int32(v))
}

func (d *data) str() string {
	k := d.vi()
	if k < 0 || k > len(*d) {
		*d = nil
		return ""
	}
	v := string((*d)[:k])
	*d = (*d)[k:]
	return v
}

func space(old []byte, n int) []byte {
	if cap(old) < n {
		return make([]byte, n)
	}
	return old[:n]
}

func frame(dst []byte, compressed bool, id int, body []byte) []byte {
	// All client frames in this workload are below the shared 256-byte threshold.
	k := 1 + len(body)
	if compressed {
		dst = append(vi(dst, k+1), 0)
	} else {
		dst = vi(dst, k)
	}
	return append(append(dst, byte(id)), body...)
}

type wire struct {
	net.Conn
	reader         *bufio.Reader
	encoded, plain []byte
	decoder        io.ReadCloser
	compressed     bool
}

func (w *wire) send(id int, body []byte) error {
	if id < 0 || id > 127 || len(body)+1 >= threshold {
		return errors.New("unexpected outbound frame size")
	}
	_, err := w.Write(frame(nil, w.compressed, id, body))
	return err
}

// Reuse the wire buffer and zlib reader, including when terrain packets arrive in bulk.
func (w *wire) read() (int, data, int, error) {
	size, err := binary.ReadUvarint(w.reader)
	if err != nil {
		return 0, nil, 0, err
	}
	if size == 0 || size >= 1<<21 {
		return 0, nil, 0, fmt.Errorf("invalid frame length %d", size)
	}
	w.encoded = space(w.encoded, int(size))
	if _, err = io.ReadFull(w.reader, w.encoded); err != nil {
		return 0, nil, 0, err
	}
	d := data(w.encoded)
	if w.compressed {
		k := d.vi()
		if k < 0 || k > limit {
			return 0, nil, 0, fmt.Errorf("invalid inflated size %d", k)
		}
		if k > 0 {
			input := bytes.NewReader(d)
			if w.decoder == nil {
				w.decoder, err = zlib.NewReader(input)
			} else {
				err = w.decoder.(zlib.Resetter).Reset(input, nil)
			}
			if err != nil {
				return 0, nil, 0, err
			}
			w.plain = space(w.plain, k+1)
			count, readErr := io.ReadFull(w.decoder, w.plain)
			if count != k || readErr != io.ErrUnexpectedEOF || input.Len() != 0 {
				return 0, nil, 0, fmt.Errorf("bad compressed packet %d/%d: %v", count, k, readErr)
			}
			d = w.plain[:k]
		}
	}
	id := d.vi()
	if id < 0 {
		return 0, nil, 0, errors.New("invalid packet ID")
	}
	return id, d, int(size), nil
}

func (w *wire) login(name string) error {
	addr := str(vi(nil, protocol), "127.0.0.1")
	addr = append(be.AppendUint16(addr, uint16(*port)), 2)
	if err := w.send(0, addr); err != nil {
		return err
	}
	if err := w.send(0, append(str(nil, name), make([]byte, 16)...)); err != nil {
		return err
	}
	negotiated := false
	for i := 0; i < 12; i++ {
		id, d, _, err := w.read()
		if err != nil {
			return err
		}
		switch id {
		case 3:
			k := d.vi()
			if k != threshold {
				return fmt.Errorf("expected compression %d, received %d", threshold, k)
			}
			negotiated = true
		case 6: // apply_options: acknowledge before the framing mode changes
			if !negotiated || !bytes.Equal(d, []byte{2}) {
				return fmt.Errorf("unsupported offline options %.32x", d)
			}
			if err = w.send(5, nil); err != nil {
				return err
			}
			w.compressed = true
		case 2:
			if !negotiated {
				return errors.New("server compression disabled")
			}
			if err = w.send(3, nil); err != nil {
				return err
			}
			w.compressed = true
			if err = w.send(0, append(str(nil, "en_us"), byte(*view), 0, 1, 127, 1, 0, 1, 0)); err != nil {
				return err
			}
			return w.configure()
		default:
			return fmt.Errorf("offline login packet %d: %.128q", id, []byte(d))
		}
	}
	return errors.New("incomplete login")
}

func (w *wire) configure() error {
	for i := 0; i < 512; i++ {
		id, d, _, err := w.read()
		if err != nil {
			return err
		}
		switch id {
		case 2:
			return fmt.Errorf("configuration disconnect %.128q", []byte(d))
		case 3:
			return w.send(3, nil)
		case 4, 5:
			err = w.send(id, d)
		case 9, 12, 20:
			return fmt.Errorf("unexpected pack, transfer or code of conduct, packet %d", id)
		case 15:
			count := d.vi()
			found := false
			if count < 0 || count > 128 {
				return errors.New("invalid known-pack list")
			}
			for j := 0; j < count; j++ {
				ns, key, version := d.str(), d.str(), d.str()
				if ns == "minecraft" && key == "core" && version == "26.4.1" {
					found = true
				}
			}
			if !found {
				return errors.New("server did not advertise minecraft:core 26.4.1")
			}
			err = w.send(7, str(str(str([]byte{1}, "minecraft"), "core"), "26.4.1"))
		}
		if err != nil {
			return err
		}
	}
	return errors.New("configuration incomplete")
}

// Coordinates lie exactly on the protocol's 1/4096 grid. Every step in one
// trial has a distinct endpoint, even when the server coalesces input ticks.
type point struct{ x, y, z int }

func (p point) add(q point) point { return point{p.x + q.x, p.y + q.y, p.z + q.z} }

func (p point) sub(q point) point { return point{p.x - q.x, p.y - q.y, p.z - q.z} }

func (p point) bytes() []byte {
	b := make([]byte, 0, 25)
	for _, v := range []int{p.x, p.y, p.z} {
		b = be.AppendUint64(b, math.Float64bits(float64(v)/unit))
	}
	return b
}

func origin(i int) point { return point{6144 + 6144*(i%10), *y * unit, 5120 + 6144*(i/10)} }

func offset(k int) point {
	// Radius .375 blocks; walking speed ~3.44 blocks/s. The 4093-step
	// cycle exceeds even the longest permitted trial (3600 samples).
	a := 2 * math.Pi * float64((k*301)%4093) / 4093
	return point{int(math.Round(1536*math.Cos(a))) - 1536, 0, int(math.Round(1536 * math.Sin(a)))}
}

func quantized(d []byte) point {
	v := func(p []byte) int { return int(math.Floor(math.Float64frombits(be.Uint64(p))*unit + .5)) }
	return point{v(d), v(d[8:]), v(d[16:])}
}

func delta(d []byte) point {
	return point{int(int16(be.Uint16(d))), int(int16(be.Uint16(d[2:]))), int(int16(be.Uint16(d[4:])))}
}

var steps = map[point]int{}

// Bucket upper bounds are 0.25 ms apart. Overflow samples remain included;
// report their actual maximum for a percentile landing beyond the bins.
type hist struct {
	bins                    [8001]uint32
	n, total, max, overflow int64
}

func (h *hist) add(ns int64) {
	h.n++
	h.total += ns
	if ns > h.max {
		h.max = ns
	}
	i := (ns + 249999) / 250000
	if i < int64(len(h.bins)) {
		h.bins[i]++
	} else {
		h.overflow++
	}
}

func (h *hist) merge(b *hist) {
	for i, v := range b.bins {
		h.bins[i] += v
	}
	h.n += b.n
	h.total += b.total
	h.overflow += b.overflow
	if b.max > h.max {
		h.max = b.max
	}
}

func (h *hist) percentile(p int64) float64 {
	target := (h.n*p + 99) / 100
	for i, b := range h.bins {
		target -= int64(b)
		if target <= 0 {
			return float64(i) / 4
		}
	}
	return float64(h.max) / 1e6
}

func (h *hist) report() object {
	avg := 0.0
	if h.n > 0 {
		avg = float64(h.total) / float64(h.n) / 1e6
	}
	return object{"n": h.n, "mean": avg, "p50": h.percentile(50), "p95": h.percentile(95), "p99": h.percentile(99), "max": float64(h.max) / 1e6, "over_2000": h.overflow}
}

type peer struct {
	pos           point
	last, matched int
	at            int64
}

type chunk struct{ x, z int32 }

type client struct {
	wire
	name                                   string
	target                                 point
	times                                  []atomic.Int64
	moves                                  [][]byte
	mu                                     sync.Mutex // one reader per connection; main takes snapshots under this lock
	loginOK, placed                        bool
	eid, serverView, sim, mode             int
	pose                                   [5]float64
	chunks                                 map[chunk]bool
	seen                                   map[int]*peer
	lastTerrain                            int64
	roster                                 map[int]*client
	startChunks, startPeers                int
	packets, frameBytes, movement, changed int
	unmatched, duplicates, order, removed  int
	corrections, extraChunks               int
	lag, gap                               hist
}

func (c *client) confirm(d data) error {
	teleport := d.vi()
	if teleport < 0 || len(d) != 60 {
		return errors.New("invalid player position")
	}
	flags := be.Uint32(d[56:])
	for i, at := range []int{0, 8, 16, 48, 52} {
		var v float64
		if i < 3 {
			v = math.Float64frombits(be.Uint64(d[at:]))
		} else {
			v = float64(math.Float32frombits(be.Uint32(d[at:])))
		}
		if flags&(1<<i) != 0 {
			v += c.pose[i]
		}
		c.pose[i] = v
	}
	ack := vi(nil, teleport)
	for _, v := range c.pose[:3] {
		ack = be.AppendUint64(ack, math.Float64bits(v))
	}
	for _, v := range c.pose[3:] {
		ack = be.AppendUint32(ack, math.Float32bits(float32(v)))
	}
	if err := c.send(0, ack); err != nil {
		return err
	}
	if !c.placed {
		if err := c.send(44, nil); err != nil {
			return err
		}
		c.placed = true
	} else if c.roster != nil {
		c.corrections++
	}
	return nil
}

func (c *client) gameLogin(d data) error {
	if len(d) < 6 || c.loginOK {
		return errors.New("invalid or duplicate play login")
	}
	c.eid = int(int32(be.Uint32(d)))
	d = d[5:]
	count := d.vi()
	if count < 1 || count > 256 {
		return errors.New("invalid dimension list")
	}
	for i := 0; i < count; i++ {
		if d.str() == "" {
			return errors.New("invalid dimension name")
		}
	}
	d.vi() // max players
	c.serverView, c.sim = d.vi(), d.vi()
	if len(d) < 3 {
		return errors.New("short play login")
	}
	d = d[3:]
	d.vi() // reduced debug, respawn, limited crafting, dimension type
	if d.str() == "" {
		return errors.New("missing play dimension")
	}
	c.mode = d.vi()
	if c.eid < 0 || c.serverView <= 0 || c.sim <= 0 || c.mode < 0 || c.mode > 3 {
		return errors.New("invalid login settings")
	}
	c.loginOK = true
	return nil
}

func (c *client) update(id int, p *peer, next point, at int64) {
	old := p.pos
	p.pos = next
	if c.roster == nil {
		return
	}
	sender := c.roster[id]
	if sender == nil {
		return
	}
	c.movement++
	if old == next {
		c.duplicates++
		return
	}
	c.changed++
	k := steps[next.sub(sender.target)]
	if k == 0 {
		c.unmatched++
		return
	}
	sent := sender.times[k].Load()
	if sent == 0 || sent > at {
		c.unmatched++
		return
	}
	if k <= p.last {
		c.order++
		return
	}
	if p.at != 0 {
		c.gap.add(at - p.at)
	}
	c.lag.add(at - sent)
	p.at = at
	p.last = k
	p.matched++
}

func (c *client) motion(kind int, d data, at int64) error {
	id := d.vi()
	p := c.seen[id]
	if p == nil {
		return nil
	} // non-player
	var next point
	switch kind {
	case 55, 56: // move_entity_pos, move_entity_pos_rot
		flags := d.vi()
		if flags < 0 {
			return errors.New("invalid motion flags")
		}
		count := flags >> 1
		if count == 0 {
			if len(d) < 6 {
				return errors.New("short delta")
			}
			next = p.pos.add(delta(d))
		} else {
			if count > 4096 || count > len(d)/7 {
				return errors.New("invalid delta path")
			}
			d = d[1:] // startImmediately
			next = p.pos
			for i := 0; i < count; i++ {
				if d.vi() < 0 || len(d) < 6 {
					return errors.New("invalid delta step")
				}
				next = next.add(delta(d))
				d = d[6:]
			}
		}
	case 36: // entity_position_sync, path type followed by endpoint(s)
		switch d.vi() {
		case 0:
			if len(d) < 24 {
				return errors.New("short absolute position")
			}
			next = quantized(d)
		case 1:
			count := d.vi()
			if count < 1 || count > 4096 || count > len(d)/25 {
				return errors.New("invalid position path")
			}
			for i := 0; i < count; i++ {
				if len(d) < 24 {
					return errors.New("short position step")
				}
				next = quantized(d)
				d = d[24:]
				if d.vi() < 0 {
					return errors.New("invalid step time")
				}
			}
		default:
			return errors.New("unknown position path")
		}
	case 129:
		if len(d) < 60 {
			return errors.New("short entity teleport")
		}
		next = quantized(d)
		flags := be.Uint32(d[56:])
		if flags&1 != 0 {
			next.x += p.pos.x
		}
		if flags&2 != 0 {
			next.y += p.pos.y
		}
		if flags&4 != 0 {
			next.z += p.pos.z
		}
	}
	c.update(id, p, next, at)
	return nil
}

func (c *client) handle(kind int, d data, size int, at int64) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.roster != nil {
		c.packets++
		c.frameBytes += size
	}
	switch kind {
	case 51:
		return c.gameLogin(d)
	case 74:
		return c.confirm(d)
	case 46:
		return c.send(28, d)
	case 63:
		return c.send(45, d)
	case 12:
		return c.send(11, be.AppendUint32(nil, math.Float32bits(8)))
	case 33:
		return fmt.Errorf("disconnected %.128q", []byte(d))
	case 85, 121:
		return fmt.Errorf("unexpected respawn/reconfiguration (%d)", kind)
	case 47, 39:
		if len(d) < 8 {
			return errors.New("short chunk")
		}
		a, b := int32(be.Uint32(d)), int32(be.Uint32(d[4:]))
		if kind == 47 {
			if len(c.chunks) >= 2048 {
				return errors.New("too many loaded chunks")
			}
			c.chunks[chunk{a, b}] = true
		} else {
			delete(c.chunks, chunk{b, a})
		}
		c.lastTerrain = at
		if c.roster != nil {
			c.extraChunks++
		}
	case 1:
		id := d.vi()
		if len(d) < 17 {
			return errors.New("short spawn")
		}
		d = d[16:]
		if d.vi() != playerType {
			return nil
		}
		if len(d) < 24 {
			return errors.New("missing player position")
		}
		if c.roster[id] != nil {
			c.removed++
		}
		if id < 0 || len(c.seen) >= 128 {
			return errors.New("invalid player roster")
		}
		c.seen[id] = &peer{pos: quantized(d)}
	case 79:
		count := d.vi()
		if count < 0 || count > 65536 || count > len(d) {
			return errors.New("bad removal list")
		}
		for i := 0; i < count; i++ {
			id := d.vi()
			if c.roster[id] != nil {
				c.removed++
			}
			delete(c.seen, id)
		}
	case 36, 55, 56, 129:
		return c.motion(kind, d, at)
	}
	return nil
}

func (c *client) run() error {
	if err := c.login(c.name); err != nil {
		return err
	}
	for {
		kind, d, size, err := c.read()
		if err != nil {
			return err
		}
		if err = c.handle(kind, d, size, now()); err != nil {
			return err
		}
	}
}

func (c *client) check(all map[int]*client) string {
	c.mu.Lock()
	defer c.mu.Unlock()
	if !c.loginOK || !c.placed {
		return "waiting for login and first teleport"
	}
	if all == nil {
		return ""
	}
	if c.pose[0] != float64(c.target.x)/unit || c.pose[1] != float64(*y) || c.pose[2] != float64(c.target.z)/unit {
		return fmt.Sprintf("waiting for tp, currently %v", c.pose[:3])
	}
	for x := int32(-1); x <= 1; x++ {
		for z := int32(-1); z <= 1; z++ {
			if !c.chunks[chunk{x, z}] {
				return fmt.Sprintf("missing terrain (%d,%d), have %d chunks", x, z, len(c.chunks))
			}
		}
	}
	if now()-c.lastTerrain < int64(time.Second) {
		return "terrain still streaming"
	}
	for id, other := range all {
		if c == other {
			continue
		}
		p := c.seen[id]
		if p == nil {
			return fmt.Sprintf("missing %s (#%d), %d peers visible", other.name, id, len(c.seen))
		}
		if p.pos != other.target {
			return fmt.Sprintf("peer %s at %v, expected %v (grid units)", other.name, p.pos, other.target)
		}
	}
	if len(c.seen) != len(all)-1 {
		return fmt.Sprintf("unexpected roster of %d peers", len(c.seen))
	}
	c.startChunks = len(c.chunks)
	c.startPeers = len(c.seen)
	return ""
}

func waitReady(cs []*client, all map[int]*client) error {
	deadline := time.Now().Add(120 * time.Second)
	stable := time.Time{}
	for {
		bad := 0
		first := ""
		for _, c := range cs {
			if msg := c.check(all); msg != "" {
				bad++
				if first == "" {
					first = c.name + ": " + msg
				}
			}
		}
		if bad == 0 {
			if all == nil || (!stable.IsZero() && time.Since(stable) > time.Second) {
				return nil
			}
			if stable.IsZero() {
				stable = time.Now()
			}
		} else {
			stable = time.Time{}
		}
		if time.Now().After(deadline) {
			return fmt.Errorf("%d clients not ready, %s", bad, first)
		}
		select {
		case err := <-fatal:
			return err
		case <-time.After(100 * time.Millisecond):
		}
	}
}

func control(in <-chan string, want string) error {
	select {
	case err := <-fatal:
		return err
	case cmd, ok := <-in:
		if !ok || cmd != want {
			return fmt.Errorf("expected stdin %q, got %q", want, cmd)
		}
		return nil
	case <-time.After(180 * time.Second):
		return fmt.Errorf("timeout waiting for %s", want)
	}
}

func summary(cs []*client, start, end time.Time, late *hist, ticks int) object {
	var lag, gap hist
	var rows []object
	valid := true
	received, changed, packets, frameBytes, matchedPairs, finalPairs, minPair := 0, 0, 0, 0, 0, 0, ticks
	for _, c := range cs {
		c.mu.Lock()
		pairs, final, minSeen := 0, 0, ticks
		for id, sender := range c.roster {
			if sender == c {
				continue
			}
			p := c.seen[id]
			if p == nil || p.matched == 0 {
				minSeen = 0
				continue
			}
			pairs++
			if p.last == ticks && p.pos == sender.target.add(offset(ticks)) {
				final++
			}
			if p.matched < minSeen {
				minSeen = p.matched
			}
		}
		ok := pairs == len(cs)-1 && final == pairs && c.unmatched+c.order+c.removed+c.corrections == 0 &&
			c.lag.n == int64(c.changed) && c.startPeers == len(cs)-1 && c.chunks[chunk{0, 0}]
		valid = valid && ok
		rows = append(rows, object{
			"name": c.name, "entity": c.eid, "valid": ok, "initial_chunks": c.startChunks, "initial_peers": c.startPeers,
			"login_view": c.serverView, "login_simulation": c.sim, "login_gamemode": c.mode,
			"packets": c.packets, "frame_body_bytes": c.frameBytes, "movement_packets": c.movement,
			"changed": c.changed, "matched": c.lag.n, "unchanged": c.duplicates, "unmatched": c.unmatched,
			"out_of_order": c.order, "corrections": c.corrections, "peer_replacements": c.removed, "terrain_updates": c.extraChunks,
			"matched_peers": pairs, "final_peers": final, "min_per_peer": minSeen,
			"latency_p95_ms": c.lag.percentile(95), "gap_p95_ms": c.gap.percentile(95),
		})
		packets += c.packets
		frameBytes += c.frameBytes
		changed += c.changed
		received += c.movement
		matchedPairs += pairs
		finalPairs += final
		if minSeen < minPair {
			minPair = minSeen
		}
		lag.merge(&c.lag)
		gap.merge(&c.gap)
		c.mu.Unlock()
	}
	expected := int64(len(cs) * (len(cs) - 1) * ticks)
	return object{
		"event": "result", "valid": valid, "protocol": protocol, "players": len(cs), "seconds": *seconds,
		"start_ns": start.UnixNano(), "end_ns": end.UnixNano(), "duration_ms": float64(end.Sub(start)) / 1e6,
		"sent": late.n, "expected": expected, "matched": lag.n, "coverage": float64(lag.n) / float64(expected),
		"movement_packets": received, "changed": changed, "packets": packets, "frame_body_bytes": frameBytes,
		"matched_pairs": matchedPairs, "final_pairs": finalPairs, "min_per_pair": minPair,
		"latency_ms": lag.report(), "gap_ms": gap.report(), "send_late_ms": late.report(), "clients": rows,
	}
}

func drive() error {
	if *port < 1024 || *port > 65535 || *n < 2 || *n > 100 || *seconds < 2 || *seconds > 180 ||
		*join < 50 || *join > 2000 || *view < 2 || *view > 16 || *y < -63 || *y > 319 || flag.NArg() != 0 {
		return errors.New("invalid test settings; see -help")
	}
	input := make(chan string, 2)
	go func() {
		defer close(input)
		s := bufio.NewScanner(os.Stdin)
		for s.Scan() {
			input <- strings.TrimSpace(s.Text())
		}
	}()
	ticks := *seconds * 20
	for k := 1; k <= ticks; k++ {
		q := offset(k)
		if steps[q] != 0 || q == (point{}) {
			return errors.New("non-unique walking trajectory")
		}
		steps[q] = k
	}
	cs := make([]*client, 0, *n)
	defer func() {
		for _, c := range cs {
			c.Close()
		}
	}()
	commands := make([]string, 0, *n)
	address := fmt.Sprintf("127.0.0.1:%d", *port)
	for i := 0; i < *n; i++ {
		if i > 0 {
			select {
			case err := <-fatal:
				return err
			case <-time.After(time.Duration(*join) * time.Millisecond):
			}
		}
		conn, err := net.DialTimeout("tcp4", address, 5*time.Second)
		if err != nil {
			return err
		}
		c := &client{wire: wire{Conn: conn, reader: bufio.NewReaderSize(conn, 65536)},
			name: fmt.Sprintf("Probe%03d", i), target: origin(i), seen: map[int]*peer{}, chunks: map[chunk]bool{},
			times: make([]atomic.Int64, ticks+1), moves: make([][]byte, ticks+1)}
		cs = append(cs, c)
		if err = conn.SetDeadline(time.Now().Add(15 * time.Minute)); err != nil {
			return err
		}
		commands = append(commands, fmt.Sprintf("tp %s %.2f %d %.2f", c.name, float64(c.target.x)/unit, *y, float64(c.target.z)/unit))
		for k := 1; k <= ticks; k++ {
			coords := c.target.add(offset(k)).bytes()
			pos := frame(make([]byte, 0, 32), true, 30, append(coords, 1))
			c.moves[k] = frame(pos, true, 13, nil) // on ground + client_tick_end in one socket write
		}
		go func(c *client) { fatal <- fmt.Errorf("%s: %w", c.name, c.run()) }(c)
	}
	if err := waitReady(cs, nil); err != nil {
		return err
	}
	roster := map[int]*client{}
	for _, c := range cs {
		if roster[c.eid] != nil {
			return fmt.Errorf("duplicate login entity %d", c.eid)
		}
		roster[c.eid] = c
	}
	emit(object{"event": "joined", "players": len(cs), "commands": commands})
	if err := waitReady(cs, roster); err != nil {
		return err
	}
	low, high := cs[0].startChunks, cs[0].startChunks
	for _, c := range cs {
		if c.startChunks < low {
			low = c.startChunks
		}
		if c.startChunks > high {
			high = c.startChunks
		}
	}
	emit(object{"event": "ready", "players": len(cs), "chunks_min": low, "chunks_max": high,
		"peers_each": len(cs) - 1, "compression": threshold, "protocol": protocol, "gomaxprocs": runtime.GOMAXPROCS(0),
		"login_view": cs[0].serverView, "login_simulation": cs[0].sim, "login_gamemode": cs[0].mode})
	if err := control(input, "start"); err != nil {
		return err
	}
	for _, c := range cs {
		if msg := c.check(roster); msg != "" {
			return fmt.Errorf("%s lost readiness: %s", c.name, msg)
		}
		c.mu.Lock()
		c.roster = roster
		c.mu.Unlock()
	}
	var late hist
	start := time.Now()
	emit(object{"event": "started", "start_ns": start.UnixNano(), "players": len(cs), "seconds": *seconds})
	// Phase-stagger clients across each 50 ms interval. Do not hide a missed
	// input period by issuing a later burst of catch-up packets.
	for k := 1; k <= ticks; k++ {
		select {
		case err := <-fatal:
			return err
		default:
		}
		for i, c := range cs {
			due := start.Add(time.Duration(k-1)*tick + time.Duration(i)*tick/time.Duration(len(cs)))
			if wait := time.Until(due); wait > 0 {
				time.Sleep(wait)
			}
			at := time.Now()
			if at.Sub(due) >= tick {
				return fmt.Errorf("input driver late by %v at tick %d, %s", at.Sub(due), k, c.name)
			}
			c.times[k].Store(at.Sub(zero).Nanoseconds())
			if _, err := c.Write(c.moves[k]); err != nil {
				return fmt.Errorf("write %s: %w", c.name, err)
			}
			late.add(at.Sub(due).Nanoseconds())
		}
	}
	time.Sleep(time.Until(start.Add(time.Duration(ticks) * tick)))
	end := time.Now()
	emit(object{"event": "finished", "start_ns": start.UnixNano(), "end_ns": end.UnixNano(), "sent": late.n})
	select {
	case err := <-fatal:
		return err
	case <-time.After(2 * time.Second):
	}
	emit(summary(cs, start, end, &late, ticks))
	return control(input, "quit")
}

func main() {
	flag.Parse()
	if err := drive(); err != nil {
		emit(object{"event": "error", "error": err.Error()})
		os.Exit(1)
	}
}
