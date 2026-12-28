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
