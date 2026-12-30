use super::*;

// Hold all IO until after ticket changes so cancellation is deterministic.
fn idle_schedule() -> GenerationSchedule {
    let (send_chunk, recv_chunk) = crossbeam::channel::unbounded();
    GenerationSchedule {
        queue: BinaryHeap::new(),
        graph: DAG::default(),
        last_level: ChunkLevel::default(),
        order: GenerationOrder::default(),
        send_level: Arc::default(),
        public_chunk_map: Arc::default(),
        loaded_chunk_changes: Arc::default(),
        chunk_map: HashMap::default(),
        dependency_candidates: HashSetType::default(),
        proto_custom_data: HashMapType::default(),
        unload_chunks: HashSetType::default(),
        waiting_for_chunks: HashSetType::default(),
        failed_reads: HashSetType::default(),
        io_lock: Arc::default(),
        running_task_count: 0,
        running_gen_count: 0,
        max_in_flight: 1,
        queue_dirty: false,
        recv_chunk,
        io_read: tokio::sync::mpsc::channel(1).0,
        io_write: tokio::sync::mpsc::channel(1).0,
        manual_saves: tokio::sync::mpsc::unbounded_channel().1,
        send_chunk,
        listener: Arc::default(),
        lighting_config: LightingEngineConfig::default(),
        last_unload: Instant::now(),
        generation_pool: None,
    }
}

#[test]
fn overlapping_views_cancel_unstarted_work_without_stale_unloads() {
    let mut schedule = idle_schedule();
    let mut levels = ChunkLoading::new(schedule.send_level.clone());
    let view = ChunkLoading::get_level_from_view_distance(2);
    let a = ChunkPos::new(-5, 0);
    let b = ChunkPos::new(3, -1);
    for (add, pos) in [
        (true, a),
        (true, b),
        (false, a),
        (true, a),
        (false, b),
        (false, a),
    ] {
        if add {
            levels.add_ticket(pos, view);
        } else {
            levels.remove_ticket(pos, view);
        }
        levels.send_change();
        schedule.apply_ticket_changes(schedule.send_level.changes());
        for (&p, &level) in &levels.pos_level {
            let holder = &schedule.chunk_map[&p];
            assert_eq!(holder.target_stage, StagedChunkEnum::level_to_stage(level));
        }
        for (&p, holder) in &schedule.chunk_map {
            let limit =
                GenerationSchedule::dependency_limit(&levels.pos_level, p, holder.target_stage);
            assert_ne!(limit, StagedChunkEnum::None, "{p:?}");
            assert!(holder.dependency_stage <= limit);
            assert_eq!(
                schedule.dependency_candidates.contains(&p),
                holder.target_stage == StagedChunkEnum::None
            );
        }
        assert!(
            schedule.unload_chunks.is_empty(),
            "queued a removed holder for unload"
        );
    }
    assert!(schedule.chunk_map.is_empty());
    assert!(schedule.dependency_candidates.is_empty());
    assert!(schedule.queue.is_empty());
    assert!(schedule.graph.nodes.is_empty());
    assert!(schedule.graph.edges.is_empty());
}

#[test]
fn cancelled_read_stays_owned_until_the_worker_returns() -> Result<(), &'static str> {
    let mut schedule = idle_schedule();
    let mut levels = ChunkLoading::new(schedule.send_level.clone());
    let pos = ChunkPos::new(-1, 4);
    let level = ChunkLoading::MAX_LEVEL - 1;
    levels.add_ticket(pos, level);
    levels.send_change();
    schedule.apply_ticket_changes(schedule.send_level.changes());
    let holder = schedule.chunk_map.get_mut(&pos).ok_or("missing read")?;
    let io = holder.tasks[StagedChunkEnum::Empty as usize];
    schedule.graph.nodes[io].in_flight = true;
    let owner = schedule
        .graph
        .nodes
        .insert(Node::new(pos, StagedChunkEnum::None));
    schedule.graph.add_edge(owner, io);
    holder.occupied = owner;
    schedule.running_task_count = 1;

    levels.remove_ticket(pos, level);
    levels.send_change();
    schedule.apply_ticket_changes(schedule.send_level.changes());
    schedule.garbage_collect_dependencies();
    assert_eq!(schedule.chunk_map[&pos].occupied, owner);
    assert!(schedule.graph.nodes.contains_key(io));
    schedule.receive_chunk(ChunkCompletion {
        position: pos,
        result: RecvChunk::GenerationFailure {
            pos,
            stage: StagedChunkEnum::Empty,
            error: "read cancelled".into(),
        },
        custom_data: None,
    });
    schedule.garbage_collect_dependencies();
    assert_eq!(schedule.running_task_count, 0);
    assert!(schedule.graph.nodes.is_empty());
    assert!(schedule.graph.edges.is_empty());
    assert!(schedule.chunk_map.is_empty());
    assert!(schedule.unload_chunks.is_empty());
    Ok(())
}

#[test]
fn failed_read_keeps_generation_blocked_and_releases_only_dependent_waiters() {
    use tokio::sync::oneshot::error::TryRecvError;

    let mut schedule = idle_schedule();
    let root = ChunkPos::new(-8, 1);
    let neighbour = ChunkPos::new(-7, 1);
    let mut direct = schedule.listener.add_single_chunk_listener(root);
    let mut dependent = schedule.listener.add_single_chunk_listener(neighbour);
    let mut unrelated = schedule
        .listener
        .add_single_chunk_listener(ChunkPos::new(50, 0));

    let nodes = &mut schedule.graph.nodes;
    let owner = nodes.insert(Node::new(root, StagedChunkEnum::None));
    let io = nodes.insert(Node::new(root, StagedChunkEnum::Empty));
    let full = nodes.insert(Node::new(neighbour, StagedChunkEnum::Full));
    nodes[io].in_flight = true;
    schedule.graph.add_edge(owner, io);
    schedule.graph.add_edge(io, full);
    let mut source = ChunkHolder {
        occupied: owner,
        target_stage: StagedChunkEnum::Empty,
        ..ChunkHolder::default()
    };
    source.tasks[StagedChunkEnum::Empty as usize] = io;
    schedule.chunk_map.insert(root, source);
    let mut target = ChunkHolder {
        current_stage: StagedChunkEnum::Empty,
        target_stage: StagedChunkEnum::Full,
        ..ChunkHolder::default()
    };
    target.tasks[StagedChunkEnum::Full as usize] = full;
    schedule.chunk_map.insert(neighbour, target);

    schedule.running_task_count = 1;
    schedule.receive_chunk(ChunkCompletion {
        position: root,
        result: RecvChunk::ReadFailure("unavailable".into()),
        custom_data: None,
    });
    assert_eq!(schedule.running_task_count, 0);
    assert!(schedule.queue.is_empty());
    assert!(schedule.chunk_map[&root].chunk.is_none());
    assert!(schedule.public_chunk_map.is_empty());
    schedule.retry_failed_reads();
    assert!(matches!(direct.try_recv(), Err(TryRecvError::Closed)));
    assert!(matches!(dependent.try_recv(), Err(TryRecvError::Closed)));
    assert!(matches!(unrelated.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(schedule.queue.len(), 1);
    assert_eq!(schedule.queue.peek().map(|entry| entry.1), Some(io));
    assert!(!schedule.graph.nodes[io].in_flight);
    assert_eq!(schedule.graph.nodes[full].in_degree, 1);
}

// Use the actual seed-zero wreck and the production start/reference cache.
// Noise and surface blocks are irrelevant to scheduler readiness.
fn wreck_schedule() -> Result<GenerationSchedule, &'static str> {
    use crate::generation::{generator::WorldGenerator, get_world_gen_with_all_settings};
    use sculith_data::dimension::Dimension;
    use sculith_util::world_seed::Seed;

    let world = get_world_gen_with_all_settings(
        Seed(0),
        Dimension::OVERWORLD,
        false,
        Vec::new(),
        String::new(),
        None,
        None,
        Some(&["shipwrecks".to_owned()]),
    );
    let WorldGenerator::Noise(generator) = world.as_ref() else {
        return Err("expected a noise generator");
    };
    let mut schedule = idle_schedule();
    schedule.running_task_count = 1;
    for x in 12..=15 {
        for z in 7..=10 {
            let pos = ChunkPos::new(x, z);
            let mut proto = Box::new(crate::ProtoChunk::new(x, z, &world));
            proto.stage = StagedChunkEnum::Biomes;
            proto.set_structure_starts(generator);
            proto.set_structure_references(generator);
            proto.stage = StagedChunkEnum::Carvers;
            let mut holder = ChunkHolder {
                target_stage: StagedChunkEnum::Full,
                current_stage: StagedChunkEnum::Carvers,
                chunk: Some(Chunk::Proto(proto)),
                ..ChunkHolder::default()
            };
            holder.tasks[StagedChunkEnum::Features as usize] = schedule
                .graph
                .nodes
                .insert(Node::new(pos, StagedChunkEnum::Features));
            schedule.chunk_map.insert(pos, holder);
        }
    }
    Ok(schedule)
}

#[test]
fn beached_wreck_uses_the_requested_slice_even_when_a_side_is_ready_first()
-> Result<(), &'static str> {
    use StagedChunkEnum::{Carvers, Features};

    let mut schedule = wreck_schedule()?;
    let west = ChunkPos::new(13, 8);
    let side = ChunkPos::new(13, 9);
    // A worker still owns a column needed by west, outside the side's read area.
    let missing = west.add_raw(0, -1);
    let column = schedule.chunk_map.remove(&missing).ok_or("north column")?;
    assert!(!schedule.is_task_ready(west, Features));
    assert!(schedule.is_task_ready(side, Features));
    schedule.order.arrivals.push_back(west);
    assert!(schedule.is_task_ready(side, Carvers));
    assert!(!schedule.is_task_ready(side, Features));
    let task = schedule.chunk_map[&side].tasks[Features as usize];
    schedule.waiting_for_chunks.insert(task);
    schedule.chunk_map.insert(missing, column);
    schedule.check_waiting_tasks();
    assert!(schedule.is_task_ready(west, Features));
    assert!(schedule.waiting_for_chunks.contains(&task));
    assert!(schedule.chunk_map[&side].occupied.is_null());

    schedule
        .chunk_map
        .get_mut(&west)
        .ok_or("west")?
        .current_stage = Features;
    schedule.check_waiting_tasks();
    assert!(!schedule.waiting_for_chunks.contains(&task));
    assert_eq!(schedule.queue.pop().map(|entry| entry.1), Some(task));
    Ok(())
}

#[test]
fn wreck_preference_releases_on_cancel_or_stall_and_never_crosses_starts()
-> Result<(), &'static str> {
    use StagedChunkEnum::Features;

    let mut schedule = wreck_schedule()?;
    let east = ChunkPos::new(14, 8);
    let side = ChunkPos::new(13, 8);
    schedule.order.forced.push(east);
    assert!(schedule.is_task_ready(east, Features));
    assert!(!schedule.is_task_ready(side, Features));
    schedule.order.arrivals.push_back(side);
    assert!(schedule.is_task_ready(side, Features));
    schedule.order.arrivals.clear();
    schedule.failed_reads.insert(east.add_raw(1, 0));
    assert!(schedule.is_task_ready(side, Features));
    schedule.failed_reads.clear();
    schedule.running_task_count = 0;
    assert!(schedule.is_task_ready(side, Features));
    schedule.running_task_count = 1;

    let task = schedule.chunk_map[&side].tasks[Features as usize];
    schedule.waiting_for_chunks.insert(task);
    schedule.apply_ticket_changes((None, Some(Vec::new())));
    assert!(!schedule.waiting_for_chunks.contains(&task));
    assert_eq!(schedule.queue.pop().map(|entry| entry.1), Some(task));

    schedule.order.forced.push(east);
    assert!(!schedule.is_task_ready(side, Features));
    let Some(Chunk::Proto(proto)) = schedule
        .chunk_map
        .get_mut(&side)
        .and_then(|holder| holder.chunk.as_mut())
    else {
        return Err("west proto");
    };
    for (_, start) in &mut proto.structure_references {
        *start = Arc::default();
    }
    assert!(schedule.is_task_ready(side, Features));
    Ok(())
}

// Reproduce a corner whose read area is ready while a worker still holds
// the outer neighbor of the requested side. Return the actual dispatch order.
fn delayed_wreck_side(cx: i32) -> Result<[ChunkPos; 2], &'static str> {
    use StagedChunkEnum::{Carvers, Features};

    let mut schedule = wreck_schedule()?;
    let center = ChunkPos::new(cx, 8);
    let across = ChunkPos::new(if cx == 14 { 13 } else { 14 }, 8);
    let side = center.add_raw(0, 1);
    let corner = across.add_raw(0, 1);
    schedule.order.arrivals.push_back(center);
    for pos in [center, across] {
        let holder = schedule.chunk_map.get_mut(&pos).ok_or("placed slice")?;
        holder.current_stage = Features;
        let key = holder.tasks[Features as usize];
        schedule.drop_node(key);
    }

    let outer = side.add_raw(side.x - corner.x, 0);
    let column = schedule.chunk_map.remove(&outer).ok_or("outer column")?;
    let worker = schedule.graph.nodes.insert(Node::new(outer, Carvers));
    let pending = schedule.chunk_map[&side].tasks[Features as usize];
    let parked = schedule.chunk_map[&corner].tasks[Features as usize];
    schedule.graph.add_edge(worker, pending);
    assert!(!schedule.is_task_ready(side, Features));
    assert!(schedule.is_task_ready(corner, Carvers));
    assert!(!schedule.is_task_ready(corner, Features));
    schedule.running_task_count = 0;
    assert!(schedule.is_task_ready(corner, Features));
    schedule.running_task_count = 1;
    schedule.order.forced.push(across);
    assert!(schedule.is_task_ready(corner, Features));
    schedule.order.forced.clear();

    // A different collector on the delayed side cannot hold this corner.
    let mut refs = Vec::new();
    let mut swap_refs = |schedule: &mut GenerationSchedule| -> Result<(), &'static str> {
        let holder = schedule.chunk_map.get_mut(&side).ok_or("side")?;
        let Some(Chunk::Proto(proto)) = holder.chunk.as_mut() else {
            return Err("side proto");
        };
        swap(&mut proto.structure_references, &mut refs);
        Ok(())
    };
    swap_refs(&mut schedule)?;
    assert!(schedule.is_task_ready(corner, Features));
    swap_refs(&mut schedule)?;
    schedule.waiting_for_chunks.insert(parked);
    schedule.chunk_map.insert(outer, column);
    schedule.drop_node(worker);
    schedule.running_task_count = 0;
    schedule.check_waiting_tasks();
    assert!(schedule.waiting_for_chunks.contains(&parked));
    let first = schedule.queue.pop().ok_or("side not released")?.1;
    assert_eq!(first, pending);
    assert!(schedule.is_task_ready(side, Features));
    let first_pos = schedule.graph.nodes[first].pos;
    schedule
        .chunk_map
        .get_mut(&first_pos)
        .ok_or("side")?
        .current_stage = Features;
    schedule.running_task_count = 1;
    schedule.drop_node(first);
    schedule.check_waiting_tasks();
    let second = schedule.queue.pop().ok_or("corner still parked")?.1;
    assert_eq!(second, parked);
    Ok([first_pos, schedule.graph.nodes[second].pos])
}

#[test]
fn delayed_wreck_side_preserves_wet_and_dry_approaches() -> Result<(), &'static str> {
    use crate::generation::{
        get_world_gen,
        proto_chunk::{GenerationCache, ProtoChunk},
        proto_chunk_test::stage_parity::{TestBlockRegistry, TestGridCache},
        structure::{
            structures::{StructurePieceBase, shipwreck::ShipwreckPiece},
            template::get_template,
        },
    };
    use sculith_data::{Block, BlockId, Rotation, dimension::Dimension};
    use sculith_util::{
        math::{block_box::BlockBox, vector3::Vector3},
        random::{RandomGenerator, worldgen_random::WorldgenRandom},
        world_seed::Seed,
    };

    let world = get_world_gen(
        Seed(0),
        Dimension::OVERWORLD,
        true,
        Vec::new(),
        String::new(),
    );
    let template = get_template("shipwreck/sideways_full").ok_or("shipwreck template")?;
    for cx in [13, 14] {
        let slices = delayed_wreck_side(cx)?;
        // Isolate access to a single source from the first slice's height roll.
        for y in [58, 59] {
            let mut wreck = ShipwreckPiece::new(
                Arc::clone(&template),
                Vector3::new(224, y, 128),
                Rotation::Clockwise90,
                true,
            );
            wreck.adjust_position_height(y);
            let mut east = ProtoChunk::new(14, 9, &world);
            east.set_block_state(225, y + 2, 145, Block::WATER.default_state);
            let mut grid = TestGridCache {
                center_pos: (13, 9),
                chunks: HashMap::from([((13, 9), ProtoChunk::new(13, 9, &world)), ((14, 9), east)]),
            };
            for pos in slices {
                grid.center_pos = (pos.x, pos.y);
                let x = 16 * pos.x;
                let bounds = BlockBox::new(x, -63, 144, x + 15, 319, 159);
                let mut random = RandomGenerator::Worldgen(WorldgenRandom::from_seed(0));
                wreck.place_in_region(&mut grid, &TestBlockRegistry, &mut random, 0, &bounds);
            }
            for (dy, z) in [(1, 145), (2, 146)] {
                let stair =
                    |x| GenerationCache::get_block_state(&grid, &Vector3::new(x, y + dy, z));
                assert!(stair(224).is_waterlogged());
                assert_eq!(stair(223).to_block_id(), BlockId::SPRUCE_STAIRS);
                assert_eq!(stair(223).is_waterlogged(), cx == 14);
            }
        }
    }
    Ok(())
}

// Each owner is ready to decorate except for an earlier origin which still
// needs terrain outside the other owner's cache. The shared column can be
// the only one containing a sulfur cave.
fn feature_pair(a: ChunkPos, b: ChunkPos) -> GenerationSchedule {
    use crate::generation::get_world_gen;
    use StagedChunkEnum::{Carvers, Features};
    use sculith_data::{chunk::Biome, dimension::Dimension};
    use sculith_util::world_seed::Seed;

    let world = get_world_gen(
        Seed(0),
        Dimension::OVERWORLD,
        false,
        Vec::new(),
        String::new(),
    );
    let mut schedule = idle_schedule();
    schedule.running_task_count = 1;
    for pos in [a, b] {
        for x in -1..=1 {
            for z in -1..=1 {
                let p = pos.add_raw(x, z);
                schedule.chunk_map.entry(p).or_insert_with(|| {
                    let mut proto = Box::new(crate::ProtoChunk::new(p.x, p.y, &world));
                    proto.stage = Carvers;
                    proto.flat_biome_map.fill(Biome::PLAINS.id);
                    ChunkHolder {
                        current_stage: Carvers,
                        target_stage: Carvers,
                        chunk: Some(Chunk::Proto(proto)),
                        ..ChunkHolder::default()
                    }
                });
            }
        }
        let mut node = Node::new(pos, Features);
        node.in_queue = true;
        let task = schedule.graph.nodes.insert(node);
        if let Some(holder) = schedule.chunk_map.get_mut(&pos) {
            holder.target_stage = Features;
            holder.tasks[Features as usize] = task;
        }
        schedule.last_level.insert(pos, 46);
    }
    schedule
}

#[test]
fn competing_sulfur_pools_follow_the_view_even_when_the_farther_origin_is_ready_first()
-> Result<(), &'static str> {
    use StagedChunkEnum::{Carvers, Features};
    use sculith_data::chunk::Biome;

    // In seed 0 the water at (-1762, 7, -479) and cave air at
    // (-1761, 7, -479) would invalidate the opposite pool's rim.
    let a = ChunkPos::new(-111, -30);
    let b = ChunkPos::new(-110, -31);
    let mut schedule = feature_pair(a, b);
    let outside = a.add_raw(-1, 0);
    let held = schedule
        .chunk_map
        .remove(&outside)
        .ok_or("missing outer column")?;
    assert!(schedule.is_task_ready(b, Features));
    let Some(Chunk::Proto(shared)) = schedule
        .chunk_map
        .get_mut(&a.add_raw(1, 0))
        .and_then(|h| h.chunk.as_mut())
    else {
        return Err("missing shared terrain");
    };
    shared.flat_biome_map[0] = Biome::SULFUR_CAVES.id;
    assert!(schedule.is_task_ready(b, Carvers));
    assert!(!schedule.is_task_ready(a, Features));
    assert!(!schedule.is_task_ready(b, Features));

    let far = a.add_raw(-100, 0);
    schedule.failed_reads.insert(far);
    assert!(!schedule.is_task_ready(b, Features));
    schedule.failed_reads.insert(outside);
    assert!(schedule.is_task_ready(b, Features));
    schedule.failed_reads.remove(&outside);
    assert!(!schedule.is_task_ready(b, Features));
    schedule.failed_reads.clear();

    schedule.chunk_map.insert(outside, held);
    assert!(schedule.is_task_ready(a, Features));
    // An approach from the east ranks B ahead of A. Neither order can
    // wait on itself or depend on which worker completed Carvers first.
    schedule.last_level.insert(b, 45);
    assert!(!schedule.is_task_ready(a, Features));
    assert!(schedule.is_task_ready(b, Features));
    let task = schedule.chunk_map[&a].tasks[Features as usize];
    schedule.graph.nodes[task].in_queue = false;
    schedule.waiting_for_chunks.insert(task);
    schedule.check_waiting_tasks();
    assert!(schedule.waiting_for_chunks.contains(&task));
    let owner = schedule.chunk_map.get_mut(&b).ok_or("missing owner")?;
    owner.current_stage = Features;
    schedule.check_waiting_tasks();
    assert!(!schedule.waiting_for_chunks.contains(&task));
    assert_eq!(schedule.queue.pop().map(|entry| entry.1), Some(task));
    Ok(())
}

#[test]
fn only_live_sulfur_writers_with_overlapping_caches_can_park_features() -> Result<(), &'static str>
{
    use StagedChunkEnum::{Carvers, Features};
    use sculith_data::chunk::Biome;

    let a = ChunkPos::new(-10, 9);
    for distance in [2, 3] {
        let b = a.add_raw(distance, 0);
        let mut schedule = feature_pair(a, b);
        let Some(Chunk::Proto(cave)) = schedule
            .chunk_map
            .get_mut(&b.add_raw(-1, 0))
            .and_then(|h| h.chunk.as_mut())
        else {
            return Err("missing cave");
        };
        cave.flat_biome_map[0] = Biome::SULFUR_CAVES.id;
        assert!(schedule.is_task_ready(a, Features));
        assert_eq!(schedule.is_task_ready(b, Features), distance == 3);
        let owner = schedule.chunk_map.get_mut(&a).ok_or("missing owner")?;
        owner.target_stage = Carvers;
        let task = owner.tasks[Features as usize];
        assert!(schedule.is_task_ready(b, Features));
        let owner = schedule.chunk_map.get_mut(&a).ok_or("missing dependency")?;
        owner.dependency_stage = Features;
        assert_eq!(schedule.is_task_ready(b, Features), distance == 3);
        schedule.graph.fast_drop_node(task);
        assert!(schedule.is_task_ready(b, Features));
    }
    Ok(())
}

#[test]
fn outer_pools_keep_their_view_after_center_delivery_until_tickets_move() -> Result<(), &'static str>
{
    use super::super::channel::Distances;
    use StagedChunkEnum::{Carvers, Features, Full};
    use sculith_data::chunk::Biome;

    let center = ChunkPos::new(-118, -32);
    let axis = center.add_raw(5, 0);
    let corner = center.add_raw(5, -1);
    let mut schedule = feature_pair(axis, corner);
    let Some(Chunk::Proto(cave)) = schedule
        .chunk_map
        .get_mut(&axis)
        .and_then(|h| h.chunk.as_mut())
    else {
        return Err("missing common pool terrain");
    };
    cave.flat_biome_map[0] = Biome::SULFUR_CAVES.id;
    let level = ChunkLoading::get_level_from_view_distance(2);
    schedule.last_level.insert(center, level);
    schedule.chunk_map.insert(
        center,
        ChunkHolder {
            current_stage: Carvers,
            target_stage: Full,
            ..ChunkHolder::default()
        },
    );
    schedule.order.consider(&schedule.last_level, center);
    schedule.apply_ticket_changes((None, Some(Vec::new())));
    assert!(schedule.is_task_ready(axis, Features));
    assert!(!schedule.is_task_ready(corner, Features));

    schedule
        .chunk_map
        .get_mut(&center)
        .ok_or("missing center")?
        .current_stage = Full;
    schedule.apply_ticket_changes((None, None));
    assert_eq!(schedule.order.single_center(), None);
    assert!(schedule.is_task_ready(axis, Features));
    assert!(!schedule.is_task_ready(corner, Features));

    // A view can move without changing the desired generation stage.
    let patch = [(center, level + 1), (center.add_raw(0, -1), level)]
        .into_iter()
        .collect();
    schedule.apply_ticket_changes((
        Some((HashMapType::default(), Distances::Patch(patch))),
        None,
    ));
    assert!(!schedule.is_task_ready(axis, Features));
    assert!(schedule.is_task_ready(corner, Features));
    Ok(())
}

#[test]
fn pool_ties_use_the_incoming_edge_before_a_neighbor_finishes() {
    use StagedChunkEnum::{Carvers, Features, Full};

    let center = ChunkPos::new(15, -16);
    let x = center.add_raw(1, 0);
    let z = center.add_raw(0, 1);
    for along_x in [false, true] {
        let mut schedule = feature_pair(x, z);
        schedule.last_level.insert(center, 41);
        schedule.last_level.insert(x, 42);
        schedule.last_level.insert(z, 42);
        schedule.chunk_map.insert(
            center,
            ChunkHolder {
                current_stage: Carvers,
                target_stage: Full,
                ..ChunkHolder::default()
            },
        );
        let edge = center.add_raw(0, -1);
        if along_x {
            schedule.chunk_map.entry(edge).or_default().current_stage = Features;
        }
        schedule.order.consider(&schedule.last_level, center);
        schedule.apply_ticket_changes((None, Some(Vec::new())));
        for _ in 0..2 {
            assert_eq!(
                schedule.waiting_for_sulfur_neighbor(x, Some(center)),
                !along_x
            );
            assert_eq!(
                schedule.waiting_for_sulfur_neighbor(z, Some(center)),
                along_x
            );
            schedule.chunk_map.entry(edge).or_default().current_stage = Features;
            schedule.apply_ticket_changes((None, Some(Vec::new())));
        }
    }
}
