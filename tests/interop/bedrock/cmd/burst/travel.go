package main

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"math"
	"net"
	"os"
	"slices"
	"sort"
	"sync"
	"time"

	"sculith-interop/internal/wireorder"

	"github.com/df-mc/go-nethernet"
	"github.com/go-gl/mathgl/mgl32"
	"github.com/google/uuid"
	"github.com/pion/webrtc/v4"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func checkTerrainTravel(address string) error {
	c, err := dialSingle(address, "TerrainProbe", nil)
	if err != nil {
		return err
	}
	defer c.Close()
	input := protocol.NewInputFlagsFromIDs(packet.InputFlagCount, []int32{packet.InputFlagHandledTeleport})
	var tick uint64
	for _, destination := range []protocol.ChunkPos{{32, 48}, {0, 0}} {
		fmt.Printf("TERRAIN_TELEPORT %d %d\n", destination[0], destination[1])
		c.SetReadDeadline(time.Now().Add(30 * time.Second))
		var publisher, terrain, moved bool
		for !publisher || !terrain || !moved {
			pk, err := c.ReadPacket()
			if err != nil {
				return fmt.Errorf("chunk %v publisher=%t terrain=%t moved=%t: %w", destination, publisher, terrain, moved, err)
			}
			switch p := pk.(type) {
			case *packet.MovePlayer:
				if p.EntityRuntimeID != c.GameData().EntityRuntimeID || p.Mode != packet.MoveModeTeleport {
					continue
				}
				tick++
				if err := c.WritePacket(&packet.PlayerAuthInput{Position: p.Position, Tick: tick, InputMode: packet.InputModeMouse, PlayMode: packet.PlayModeScreen, InputData: input}); err != nil {
					return err
				}
				if err := c.Flush(); err != nil {
					return err
				}
				moved = protocol.ChunkPos{int32(math.Floor(float64(p.Position[0]))) >> 4, int32(math.Floor(float64(p.Position[2]))) >> 4} == destination
			case *packet.NetworkChunkPublisherUpdate:
				publisher = protocol.ChunkPos{p.Position[0] >> 4, p.Position[2] >> 4} == destination && p.Radius >= 16*16
			case *packet.LevelChunk:
				if publisher && p.Position == destination {
					terrain = true
				}
			}
		}
		fmt.Printf("TERRAIN_RECEIVED %d %d\n", destination[0], destination[1])
	}
	return nil
}

type travelConfig struct {
	Address              string        `json:"address"`
	Cache                bool          `json:"cache_enabled"`
	Chunks               int           `json:"travel_chunks"`
	Speed                float64       `json:"speed_blocks_per_tick"`
	Fly                  bool          `json:"fly"`
	West                 bool          `json:"west,omitempty"`
	Radius               int           `json:"requested_radius"`
	Settle               time.Duration `json:"-"`
	DropOutsidePublisher bool          `json:"drop_outside_publisher"`
	RequireNearby        bool          `json:"require_nearby,omitempty"`
}

type pendingColumn struct {
	receivedAt        time.Time
	hashes            []uint64
	insidePubCenter   bool
	insideChunkRadius bool
}

type outsideSample struct {
	Leg         string            `json:"leg"`
	Chunk       protocol.ChunkPos `json:"chunk"`
	PubPos      protocol.BlockPos `json:"publisher_pos"`
	PubRadius   uint32            `json:"publisher_radius"`
	ChunkRadius int               `json:"chunk_radius"`
	CenterDist  float64           `json:"center_dist_blocks"`
	NearestDist float64           `json:"nearest_dist_blocks"`
	PlayerChunk protocol.ChunkPos `json:"player_chunk"`
}

type publisherAnomaly struct {
	Leg         string            `json:"leg"`
	PubPos      protocol.BlockPos `json:"publisher_pos"`
	PubChunk    protocol.ChunkPos `json:"publisher_chunk"`
	PubRadius   uint32            `json:"publisher_radius"`
	PlayerChunk protocol.ChunkPos `json:"player_chunk"`
	ChunkLag    float64           `json:"chunk_lag"`
}

type rubberbandSample struct {
	Leg      string     `json:"leg"`
	FromPos  mgl32.Vec3 `json:"from_pos"`
	Teleport mgl32.Vec3 `json:"teleport_pos"`
}

type missingWindow struct {
	Expected int                 `json:"expected"`
	Missing  int                 `json:"missing"`
	Samples  []protocol.ChunkPos `json:"samples,omitempty"`
}

type coverageView struct {
	Ring3x3 missingWindow `json:"ring_3x3"`
	Ring5x5 missingWindow `json:"ring_5x5"`
	Forward missingWindow `json:"forward"`
	Circle  missingWindow `json:"circle"`
}

type legReport struct {
	Nearby                    *nearbyReport       `json:"nearby,omitempty"`
	Leg                       string              `json:"leg"`
	FinalPos                  mgl32.Vec3          `json:"final_pos"`
	FinalChunk                protocol.ChunkPos   `json:"final_chunk"`
	LastPublisherPos          protocol.BlockPos   `json:"last_publisher_pos"`
	LastPublisherChunk        protocol.ChunkPos   `json:"last_publisher_chunk"`
	LastPublisherRadius       uint32              `json:"last_publisher_radius"`
	ChunkRadius               int                 `json:"chunk_radius"`
	PublisherUpdates          int                 `json:"publisher_updates"`
	Rubberbands               int                 `json:"rubberbands"`
	UnresolvedChunkCount      int                 `json:"unresolved_chunk_count"`
	UnresolvedBlobCount       int                 `json:"unresolved_blob_count"`
	UnresolvedSamples         []protocol.ChunkPos `json:"unresolved_samples,omitempty"`
	LevelChunkCount           int                 `json:"level_chunk_count"`
	CachedChunkCount          int                 `json:"cached_chunk_count"`
	InlineChunkCount          int                 `json:"inline_chunk_count"`
	InlineFallbackCount       int                 `json:"inline_fallback_count"`
	DroppedOutsidePublisher   int                 `json:"dropped_outside_publisher_count"`
	OutsidePublisherCenter    int                 `json:"outside_publisher_center_count"`
	OutsidePublisherNearest   int                 `json:"outside_publisher_nearest_count"`
	OutsideChunkRadius        int                 `json:"outside_chunk_radius_count"`
	MaxBlobDelayMS            float64             `json:"max_blob_delay_ms"`
	MaxChunkResolveDelayMS    float64             `json:"max_chunk_resolve_delay_ms"`
	TotalMissRequests         int                 `json:"total_miss_requests"`
	TotalMissResponses        int                 `json:"total_miss_responses"`
	MaxMissResponseBlobs      int                 `json:"max_miss_response_blobs"`
	MaxMissResponseBytes      int                 `json:"max_miss_response_bytes"`
	RawComplete               coverageView        `json:"raw_complete"`
	PublisherFilteredComplete coverageView        `json:"publisher_filtered_complete"`
	ChunkRadiusFiltered       coverageView        `json:"chunk_radius_filtered_complete"`
}

type travelReport struct {
	Config                   travelConfig       `json:"config"`
	SettleSeconds            float64            `json:"settle_seconds"`
	SpawnPos                 mgl32.Vec3         `json:"spawn_pos"`
	InitialChunkRadius       int                `json:"initial_chunk_radius"`
	AllowFlying              bool               `json:"allow_flying"`
	AbilitiesFlying          bool               `json:"abilities_flying"`
	NoPublisherChunkCount    int                `json:"no_publisher_chunk_count"`
	MaxDistFromPubCenter     float64            `json:"max_block_dist_from_publisher_center"`
	MaxDistFromPubNearest    float64            `json:"max_block_dist_from_publisher_nearest"`
	TotalMissHashesRequested int                `json:"total_miss_hashes_requested"`
	TotalHitsReported        int                `json:"total_hits_reported"`
	TotalMissBlobsReceived   int                `json:"total_miss_blobs_received"`
	BlobStoreEntries         int                `json:"blob_store_entries"`
	OutsideSamples           []outsideSample    `json:"outside_samples,omitempty"`
	PublisherAnomalies       []publisherAnomaly `json:"publisher_anomalies,omitempty"`
	RubberbandSamples        []rubberbandSample `json:"rubberband_samples,omitempty"`
	Legs                     []legReport        `json:"legs"`
	ReaderError              string             `json:"reader_error,omitempty"`
}

type travelState struct {
	floors                   map[protocol.ChunkPos]floorSource
	mu                       sync.Mutex
	cfg                      travelConfig
	entityRuntimeID          uint64
	pos                      mgl32.Vec3
	pendingTeleport          *mgl32.Vec3
	legName                  string
	chunkRadius              int
	hasPublisher             bool
	lastPublisherPos         protocol.BlockPos
	lastPublisherRadius      uint32
	publisherUpdates         int
	rubberbands              int
	rubberbandSamples        []rubberbandSample
	blobs                    map[uint64][]byte
	inFlightBlobs            map[uint64]time.Time
	unresolvedColumns        map[protocol.ChunkPos]*pendingColumn
	rawComplete              map[protocol.ChunkPos]time.Time
	publisherComplete        map[protocol.ChunkPos]time.Time
	chunkRadiusComplete      map[protocol.ChunkPos]time.Time
	levelChunkCount          int
	cachedChunkCount         int
	inlineChunkCount         int
	inlineFallbackCount      int
	droppedOutsidePublisher  int
	noPublisherChunkCount    int
	outsidePubCenterCount    int
	outsidePubNearestCount   int
	outsideChunkRadiusCount  int
	maxDistPubCenter         float64
	maxDistPubNearest        float64
	outsideSamples           []outsideSample
	publisherAnomalies       []publisherAnomaly
	totalMissRequests        int
	totalMissHashesRequested int
	totalHitsReported        int
	totalMissResponses       int
	totalMissBlobsReceived   int
	maxMissResponseBlobs     int
	maxMissResponseBytes     int
	maxBlobDelayMS           float64
	maxChunkResolveDelayMS   float64
	lastTerrainActivity      time.Time
	allowFlying              bool
	abilitiesFlying          bool
	readerError              string
}

func chunkOfPos(pos mgl32.Vec3) protocol.ChunkPos {
	return protocol.ChunkPos{
		int32(math.Floor(float64(pos[0]))) >> 4,
		int32(math.Floor(float64(pos[2]))) >> 4,
	}
}

func dialTravel(address string, cache, west bool) (*travelClient, error) {
	settings := loopbackSettings(net.IPv4(127, 0, 0, 1))
	api := webrtc.NewAPI(webrtc.WithSettingEngine(settings))
	minecraft.RegisterNetwork("travel", func(log *slog.Logger) minecraft.Network {
		return minecraft.NetherNet{Log: log, Dialer: nethernet.Dialer{API: api}}
	})
	client := &travelClient{terrain: wireorder.New(1024, 8<<20)}
	d := minecraft.Dialer{
		PacketFunc:        client.capture,
		EnableClientCache: cache,
		ErrorLog:          slog.New(slog.NewTextHandler(io.Discard, nil)),
	}
	d.IdentityData.DisplayName = "TravelProbe"
	if west {
		d.IdentityData.DisplayName = "TravelWest"
	}
	d.IdentityData.Identity = uuid.NewSHA1(uuid.NameSpaceDNS, []byte(d.IdentityData.DisplayName)).String()
	ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
	defer cancel()
	c, err := d.DialContext(ctx, "travel", "http://"+address)
	if err != nil {
		return nil, err
	}
	c.SetReadDeadline(time.Now().Add(45 * time.Second))
	if err = c.DoSpawn(); err != nil {
		c.Close()
		return nil, err
	}
	c.SetReadDeadline(time.Time{})
	client.Conn = c
	return client, nil
}

func (s *travelState) readLoop(c *travelClient, done chan<- struct{}) {
	defer close(done)
	for {
		pk, err := c.ReadPacket()
		if err != nil {
			s.mu.Lock()
			s.readerError = err.Error()
			s.mu.Unlock()
			return
		}
		now := time.Now()
		switch v := pk.(type) {
		case *packet.NetworkStackLatency:
			if v.NeedsResponse {
				_ = c.WritePacket(&packet.NetworkStackLatency{Timestamp: v.Timestamp})
				_ = c.Flush()
			}
		case *packet.UpdateAbilities:
			s.mu.Lock()
			for _, layer := range v.AbilityData.Layers {
				if layer.Type == protocol.AbilityLayerTypeBase {
					s.allowFlying = (layer.Values & protocol.AbilityMayFly) != 0
					s.abilitiesFlying = (layer.Values & protocol.AbilityFlying) != 0
				}
			}
			s.mu.Unlock()
		case *packet.ChunkRadiusUpdated:
			s.mu.Lock()
			s.chunkRadius = int(v.ChunkRadius)
			s.mu.Unlock()
		case *packet.NetworkChunkPublisherUpdate:
			s.mu.Lock()
			s.hasPublisher = true
			s.lastPublisherPos = v.Position
			s.lastPublisherRadius = v.Radius
			s.publisherUpdates++
			pubChunk := protocol.ChunkPos{v.Position[0] >> 4, v.Position[2] >> 4}
			pChunk := chunkOfPos(s.pos)
			lag := math.Hypot(float64(pubChunk[0]-pChunk[0]), float64(pubChunk[1]-pChunk[1]))
			if (lag > 2.0 || v.Radius < uint32(s.chunkRadius)*16) && len(s.publisherAnomalies) < 32 {
				s.publisherAnomalies = append(s.publisherAnomalies, publisherAnomaly{
					Leg:         s.legName,
					PubPos:      v.Position,
					PubChunk:    pubChunk,
					PubRadius:   v.Radius,
					PlayerChunk: pChunk,
					ChunkLag:    math.Round(lag*100) / 100,
				})
			}
			s.mu.Unlock()
		case *packet.MovePlayer:
			s.mu.Lock()
			if v.EntityRuntimeID == s.entityRuntimeID && v.Mode == packet.MoveModeTeleport {
				posCopy := v.Position
				s.pendingTeleport = &posCopy
				if s.legName != "initial" {
					s.rubberbands++
					if len(s.rubberbandSamples) < 10 {
						s.rubberbandSamples = append(s.rubberbandSamples, rubberbandSample{
							Leg:      s.legName,
							FromPos:  s.pos,
							Teleport: v.Position,
						})
					}
				}
			}
			s.mu.Unlock()
		case *packet.LevelChunk:
			hits, misses := s.handleLevelChunk(v, now)
			if len(hits) > 0 || len(misses) > 0 {
				_ = c.WritePacket(&packet.ClientCacheBlobStatus{
					HitHashes:  hits,
					MissHashes: misses,
				})
				_ = c.Flush()
			}
		case *packet.ClientCacheMissResponse:
			s.handleMissResponse(v, now)
		}
	}
}

func (s *travelState) handleLevelChunk(v *packet.LevelChunk, now time.Time) (hits, misses []uint64) {
	s.mu.Lock()
	defer s.mu.Unlock()

	s.lastTerrainActivity = now
	s.levelChunkCount++
	if s.cfg.RequireNearby && v.Dimension != 0 {
		return nil, nil
	}

	cx := float64(v.Position[0])*16 + 8.0
	cz := float64(v.Position[1])*16 + 8.0
	minX := float64(v.Position[0] * 16)
	maxX := minX + 16.0
	minZ := float64(v.Position[1] * 16)
	maxZ := minZ + 16.0

	insidePubCenter := false
	insidePubNearest := false
	insideChunkRadius := false
	if !s.hasPublisher {
		s.noPublisherChunkCount++
	} else {
		px := float64(s.lastPublisherPos[0])
		pz := float64(s.lastPublisherPos[2])
		centerDist := math.Hypot(cx-px, cz-pz)
		nx := math.Max(minX, math.Min(px, maxX))
		nz := math.Max(minZ, math.Min(pz, maxZ))
		nearestDist := math.Hypot(nx-px, nz-pz)
		if centerDist > s.maxDistPubCenter {
			s.maxDistPubCenter = centerDist
		}
		if nearestDist > s.maxDistPubNearest {
			s.maxDistPubNearest = nearestDist
		}
		insidePubCenter = centerDist <= float64(s.lastPublisherRadius)
		insidePubNearest = nearestDist <= float64(s.lastPublisherRadius)
		insideChunkRadius = centerDist <= float64(s.chunkRadius*16)
		if !insidePubCenter {
			s.outsidePubCenterCount++
		}
		if !insidePubNearest {
			s.outsidePubNearestCount++
		}
		if !insideChunkRadius {
			s.outsideChunkRadiusCount++
		}
		if (!insidePubCenter || !insideChunkRadius) && len(s.outsideSamples) < 25 {
			s.outsideSamples = append(s.outsideSamples, outsideSample{
				Leg:         s.legName,
				Chunk:       v.Position,
				PubPos:      s.lastPublisherPos,
				PubRadius:   s.lastPublisherRadius,
				ChunkRadius: s.chunkRadius,
				CenterDist:  math.Round(centerDist*100) / 100,
				NearestDist: math.Round(nearestDist*100) / 100,
				PlayerChunk: chunkOfPos(s.pos),
			})
		}
	}

	if s.cfg.DropOutsidePublisher && !insidePubCenter {
		s.droppedOutsidePublisher++
		return nil, nil
	}

	if s.cfg.RequireNearby {
		s.trackFloor(v, insidePubCenter)
	}

	if !v.CacheEnabled {
		s.inlineChunkCount++
		if s.cfg.Cache {
			s.inlineFallbackCount++
		}
		s.rawComplete[v.Position] = now
		if insidePubCenter {
			s.publisherComplete[v.Position] = now
		}
		if insideChunkRadius {
			s.chunkRadiusComplete[v.Position] = now
		}
		delete(s.unresolvedColumns, v.Position)
		return nil, nil
	}

	s.cachedChunkCount++
	seenHit := make(map[uint64]struct{}, len(v.BlobHashes))
	seenMiss := make(map[uint64]struct{}, len(v.BlobHashes))
	allResolved := true
	for _, h := range v.BlobHashes {
		if data, ok := s.blobs[h]; ok && (!s.cfg.RequireNearby || len(data) > 0) {
			if _, dup := seenHit[h]; !dup {
				seenHit[h] = struct{}{}
				hits = append(hits, h)
			}
			continue
		}
		allResolved = false
		if _, inFlight := s.inFlightBlobs[h]; !inFlight {
			if _, dup := seenMiss[h]; !dup {
				seenMiss[h] = struct{}{}
				misses = append(misses, h)
				s.inFlightBlobs[h] = now
			}
		}
	}

	if allResolved {
		s.rawComplete[v.Position] = now
		if insidePubCenter {
			s.publisherComplete[v.Position] = now
		}
		if insideChunkRadius {
			s.chunkRadiusComplete[v.Position] = now
		}
		delete(s.unresolvedColumns, v.Position)
	} else {
		s.unresolvedColumns[v.Position] = &pendingColumn{
			receivedAt:        now,
			hashes:            slices.Clone(v.BlobHashes),
			insidePubCenter:   insidePubCenter,
			insideChunkRadius: insideChunkRadius,
		}
	}

	if len(hits) > 0 || len(misses) > 0 {
		s.totalMissRequests++
		s.totalMissHashesRequested += len(misses)
		s.totalHitsReported += len(hits)
	}
	return hits, misses
}

func (s *travelState) handleMissResponse(v *packet.ClientCacheMissResponse, now time.Time) {
	s.mu.Lock()
	defer s.mu.Unlock()

	s.lastTerrainActivity = now
	s.totalMissResponses++
	s.totalMissBlobsReceived += len(v.Blobs)
	if len(v.Blobs) > s.maxMissResponseBlobs {
		s.maxMissResponseBlobs = len(v.Blobs)
	}
	respBytes := 0
	for _, b := range v.Blobs {
		respBytes += 8 + len(b.Payload)
		s.blobs[b.Hash] = b.Payload
		if reqAt, ok := s.inFlightBlobs[b.Hash]; ok {
			delay := ms(now.Sub(reqAt))
			if delay > s.maxBlobDelayMS {
				s.maxBlobDelayMS = delay
			}
			delete(s.inFlightBlobs, b.Hash)
		}
	}
	if respBytes > s.maxMissResponseBytes {
		s.maxMissResponseBytes = respBytes
	}

	for pos, col := range s.unresolvedColumns {
		resolved := true
		for _, h := range col.hashes {
			if data, ok := s.blobs[h]; !ok || (s.cfg.RequireNearby && len(data) == 0) {
				resolved = false
				break
			}
		}
		if !resolved {
			continue
		}
		delay := ms(now.Sub(col.receivedAt))
		if delay > s.maxChunkResolveDelayMS {
			s.maxChunkResolveDelayMS = delay
		}
		s.rawComplete[pos] = now
		if col.insidePubCenter {
			s.publisherComplete[pos] = now
		}
		if col.insideChunkRadius {
			s.chunkRadiusComplete[pos] = now
		}
		delete(s.unresolvedColumns, pos)
	}
}

func computeCoverage(have map[protocol.ChunkPos]time.Time, center protocol.ChunkPos, radius int, forwardMode string) coverageView {
	var view coverageView

	check := func(w *missingWindow, pos protocol.ChunkPos) {
		w.Expected++
		if _, ok := have[pos]; !ok {
			w.Missing++
			if len(w.Samples) < 12 {
				w.Samples = append(w.Samples, pos)
			}
		}
	}

	for dx := int32(-1); dx <= 1; dx++ {
		for dz := int32(-1); dz <= 1; dz++ {
			check(&view.Ring3x3, protocol.ChunkPos{center[0] + dx, center[1] + dz})
		}
	}
	for dx := int32(-2); dx <= 2; dx++ {
		for dz := int32(-2); dz <= 2; dz++ {
			check(&view.Ring5x5, protocol.ChunkPos{center[0] + dx, center[1] + dz})
		}
	}
	r := int32(radius)
	for dx := -r; dx <= r; dx++ {
		for dz := -r; dz <= r; dz++ {
			if dx*dx+dz*dz <= r*r {
				pos := protocol.ChunkPos{center[0] + dx, center[1] + dz}
				check(&view.Circle, pos)
				x, z := dx, dz
				if forwardMode == "west" || forwardMode == "northwest" {
					x, z = -x, -z
				}
				switch forwardMode {
				case "east", "west":
					if x >= 1 && z >= -2 && z <= 2 {
						check(&view.Forward, pos)
					}
				case "southeast", "northwest":
					if x >= 0 && z >= 0 && (x > 0 || z > 0) && x-z >= -2 && x-z <= 2 {
						check(&view.Forward, pos)
					}
				default:
					if dz >= -2 && dz <= 2 && dx >= -2 && dx <= 2 {
						check(&view.Forward, pos)
					}
				}
			}
		}
	}
	return view
}

func (s *travelState) snapshot(leg, forwardMode string, nearby *nearbyReport) legReport {
	s.mu.Lock()
	defer s.mu.Unlock()

	if nearby != nil {
		nearby.SettledMissing = s.nearbyMissing(0, nil)
	}
	finalChunk := chunkOfPos(s.pos)
	unresolvedSamples := make([]protocol.ChunkPos, 0, min(len(s.unresolvedColumns), 12))
	for pos := range s.unresolvedColumns {
		unresolvedSamples = append(unresolvedSamples, pos)
	}
	sort.Slice(unresolvedSamples, func(i, j int) bool {
		if unresolvedSamples[i][0] != unresolvedSamples[j][0] {
			return unresolvedSamples[i][0] < unresolvedSamples[j][0]
		}
		return unresolvedSamples[i][1] < unresolvedSamples[j][1]
	})
	if len(unresolvedSamples) > 12 {
		unresolvedSamples = unresolvedSamples[:12]
	}

	return legReport{
		Nearby:                    nearby,
		Leg:                       leg,
		FinalPos:                  s.pos,
		FinalChunk:                finalChunk,
		LastPublisherPos:          s.lastPublisherPos,
		LastPublisherChunk:        protocol.ChunkPos{s.lastPublisherPos[0] >> 4, s.lastPublisherPos[2] >> 4},
		LastPublisherRadius:       s.lastPublisherRadius,
		ChunkRadius:               s.chunkRadius,
		PublisherUpdates:          s.publisherUpdates,
		Rubberbands:               s.rubberbands,
		UnresolvedChunkCount:      len(s.unresolvedColumns),
		UnresolvedBlobCount:       len(s.inFlightBlobs),
		UnresolvedSamples:         unresolvedSamples,
		LevelChunkCount:           s.levelChunkCount,
		CachedChunkCount:          s.cachedChunkCount,
		InlineChunkCount:          s.inlineChunkCount,
		InlineFallbackCount:       s.inlineFallbackCount,
		DroppedOutsidePublisher:   s.droppedOutsidePublisher,
		OutsidePublisherCenter:    s.outsidePubCenterCount,
		OutsidePublisherNearest:   s.outsidePubNearestCount,
		OutsideChunkRadius:        s.outsideChunkRadiusCount,
		MaxBlobDelayMS:            math.Round(s.maxBlobDelayMS*100) / 100,
		MaxChunkResolveDelayMS:    math.Round(s.maxChunkResolveDelayMS*100) / 100,
		TotalMissRequests:         s.totalMissRequests,
		TotalMissResponses:        s.totalMissResponses,
		MaxMissResponseBlobs:      s.maxMissResponseBlobs,
		MaxMissResponseBytes:      s.maxMissResponseBytes,
		RawComplete:               computeCoverage(s.rawComplete, finalChunk, s.chunkRadius, forwardMode),
		PublisherFilteredComplete: computeCoverage(s.publisherComplete, finalChunk, s.chunkRadius, forwardMode),
		ChunkRadiusFiltered:       computeCoverage(s.chunkRadiusComplete, finalChunk, s.chunkRadius, forwardMode),
	}
}

func runTerrainTravel(cfg travelConfig, outputPath string) error {
	if cfg.Chunks < 1 {
		cfg.Chunks = 32
	}
	if cfg.Speed <= 0 {
		cfg.Speed = 0.45
	}
	if cfg.Radius <= 0 {
		cfg.Radius = 16
	}
	if cfg.Settle <= 0 {
		cfg.Settle = 15 * time.Second
	}

	c, err := dialTravel(cfg.Address, cfg.Cache, cfg.West)
	if err != nil {
		return err
	}
	defer c.Close()

	g := c.GameData()
	state := &travelState{
		cfg:                 cfg,
		entityRuntimeID:     g.EntityRuntimeID,
		pos:                 g.PlayerPosition,
		legName:             "initial",
		chunkRadius:         c.ChunkRadius(),
		blobs:               make(map[uint64][]byte),
		inFlightBlobs:       make(map[uint64]time.Time),
		unresolvedColumns:   make(map[protocol.ChunkPos]*pendingColumn),
		rawComplete:         make(map[protocol.ChunkPos]time.Time),
		publisherComplete:   make(map[protocol.ChunkPos]time.Time),
		chunkRadiusComplete: make(map[protocol.ChunkPos]time.Time),
		lastTerrainActivity: time.Now(),
	}

	if cfg.RequireNearby {
		if g.Dimension != 0 {
			return fmt.Errorf("nearby terrain check needs the Overworld")
		}
		state.floors = make(map[protocol.ChunkPos]floorSource)
	}

	readerDone := make(chan struct{})
	go state.readLoop(c, readerDone)

	if cfg.Radius != state.chunkRadius {
		if err := c.WritePacket(&packet.RequestChunkRadius{
			ChunkRadius:    int32(cfg.Radius),
			MaxChunkRadius: uint8(cfg.Radius),
		}); err != nil {
			return err
		}
		if err := c.Flush(); err != nil {
			return err
		}
	}

	var tick uint64
	flying := false
	sendInput := func(dx, dy, dz float32, startFlying bool) error {
		tick++
		var flagIDs []int32
		delta := mgl32.Vec3{dx, dy, dz}
		if flying {
			if startFlying {
				flagIDs = append(flagIDs, packet.InputFlagStartFlying)
			}
		} else {
			flagIDs = append(flagIDs, packet.InputFlagVerticalCollision)
			delta[1] = -0.08
		}
		state.mu.Lock()
		if state.pendingTeleport != nil {
			state.pos = *state.pendingTeleport
			state.pendingTeleport = nil
			flagIDs = append(flagIDs, packet.InputFlagHandledTeleport)
			delta = mgl32.Vec3{}
		} else {
			state.pos[0] += dx
			state.pos[1] += dy
			state.pos[2] += dz
		}
		pos := state.pos
		state.mu.Unlock()

		flags := protocol.NewInputFlagsFromIDs(packet.InputFlagCount, flagIDs)
		if err := c.WritePacket(&packet.PlayerAuthInput{
			Position:          pos,
			Tick:              tick,
			Delta:             delta,
			InputMode:         packet.InputModeMouse,
			PlayMode:          packet.PlayModeScreen,
			InteractionModel:  packet.InteractionModelCrosshair,
			InputData:         flags,
			CameraOrientation: mgl32.Vec3{0, 0, 1},
		}); err != nil {
			return err
		}
		return c.Flush()
	}

	// Send an initial input tick and wait for spawn terrain to settle.
	if err := sendInput(0, 0, 0, false); err != nil {
		return err
	}
	ticker := time.NewTicker(time.Second / 20)
	defer ticker.Stop()

	initialDeadline := time.Now().Add(15 * time.Second)
	for time.Now().Before(initialDeadline) {
		select {
		case <-readerDone:
			state.mu.Lock()
			msg := state.readerError
			state.mu.Unlock()
			return fmt.Errorf("connection closed during initial settle: %s", msg)
		case <-ticker.C:
			if err := sendInput(0, 0, 0, false); err != nil {
				return err
			}
			state.mu.Lock()
			settled := state.levelChunkCount > 0 && len(state.unresolvedColumns) == 0 && time.Since(state.lastTerrainActivity) >= 2*time.Second
			state.mu.Unlock()
			if settled {
				goto initialDone
			}
		}
	}
initialDone:

	legs := []legReport{state.snapshot("initial", "initial", nil)}

	if cfg.Fly {
		state.mu.Lock()
		state.legName = "climb"
		curY := state.pos[1]
		state.mu.Unlock()

		if err := c.WritePacket(&packet.RequestAbility{
			Ability: packet.AbilityFlying,
			Value:   true,
		}); err != nil {
			return err
		}
		if err := c.Flush(); err != nil {
			return err
		}
		flying = true
		if err := sendInput(0, 0, 0, true); err != nil {
			return err
		}
		targetY := float32(130.0)
		if curY > targetY {
			targetY = curY
		}
		for curY < targetY {
			select {
			case <-readerDone:
				return fmt.Errorf("connection closed during climb")
			case <-ticker.C:
				stepY := float32(0.5)
				if curY+stepY > targetY {
					stepY = targetY - curY
				}
				if err := sendInput(0, stepY, 0, false); err != nil {
					return err
				}
				state.mu.Lock()
				curY = state.pos[1]
				state.mu.Unlock()
			}
		}
	}

	runLeg := func(name string, totalX, totalZ float64, forwardMode string) error {
		state.mu.Lock()
		state.legName = name
		var nearby *nearbyReport
		if cfg.RequireNearby {
			nearby = &nearbyReport{}
		}
		state.mu.Unlock()

		dist := math.Hypot(totalX, totalZ)
		steps := int(math.Ceil(dist / cfg.Speed))
		if steps < 1 {
			steps = 1
		}
		stepX := float32(totalX / float64(steps))
		stepZ := float32(totalZ / float64(steps))
		for step := 0; step < steps; step++ {
			select {
			case <-readerDone:
				state.mu.Lock()
				msg := state.readerError
				state.mu.Unlock()
				return fmt.Errorf("connection closed during %s: %s", name, msg)
			case <-ticker.C:
				if err := sendInput(stepX, 0, stepZ, false); err != nil {
					return err
				}
				if cfg.RequireNearby && ((step+1)%9 == 0 || step+1 == steps) {
					state.mu.Lock()
					state.nearbyMissing(tick, nearby)
					state.mu.Unlock()
				}
			}
		}

		state.mu.Lock()
		state.legName = name + "_settle"
		state.mu.Unlock()
		settleUntil := time.Now().Add(cfg.Settle)
		for time.Now().Before(settleUntil) {
			select {
			case <-readerDone:
				state.mu.Lock()
				msg := state.readerError
				state.mu.Unlock()
				return fmt.Errorf("connection closed during %s settle: %s", name, msg)
			case <-ticker.C:
				if err := sendInput(0, 0, 0, false); err != nil {
					return err
				}
			}
		}
		legs = append(legs, state.snapshot(name, forwardMode, nearby))
		return nil
	}

	axis, diagonal, sign := "east", "southeast", 1.0
	if cfg.West {
		axis, diagonal, sign = "west", "northwest", -1
	}
	if err := runLeg("leg1_"+axis, sign*float64(cfg.Chunks*16), 0, axis); err != nil {
		return err
	}
	diagChunks := 20
	if cfg.Chunks < diagChunks {
		diagChunks = cfg.Chunks
	}
	delta := sign * float64(diagChunks*16)
	if err := runLeg("leg2_"+diagonal, delta, delta, diagonal); err != nil {
		return err
	}

	state.mu.Lock()
	report := travelReport{
		Config:                   cfg,
		SettleSeconds:            cfg.Settle.Seconds(),
		SpawnPos:                 g.PlayerPosition,
		InitialChunkRadius:       c.ChunkRadius(),
		AllowFlying:              state.allowFlying,
		AbilitiesFlying:          state.abilitiesFlying,
		NoPublisherChunkCount:    state.noPublisherChunkCount,
		MaxDistFromPubCenter:     math.Round(state.maxDistPubCenter*100) / 100,
		MaxDistFromPubNearest:    math.Round(state.maxDistPubNearest*100) / 100,
		TotalMissHashesRequested: state.totalMissHashesRequested,
		TotalHitsReported:        state.totalHitsReported,
		TotalMissBlobsReceived:   state.totalMissBlobsReceived,
		BlobStoreEntries:         len(state.blobs),
		OutsideSamples:           state.outsideSamples,
		PublisherAnomalies:       state.publisherAnomalies,
		RubberbandSamples:        state.rubberbandSamples,
		Legs:                     legs,
		ReaderError:              state.readerError,
	}
	state.mu.Unlock()

	encoded, err := json.MarshalIndent(report, "", "  ")
	if err != nil {
		return err
	}
	if outputPath != "" {
		if err := os.WriteFile(outputPath, append(encoded, '\n'), 0644); err != nil {
			return err
		}
	}
	fmt.Println(string(encoded))
	if cfg.RequireNearby {
		return report.checkNearby()
	}
	return nil
}
