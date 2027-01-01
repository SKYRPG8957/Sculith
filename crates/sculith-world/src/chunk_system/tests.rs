use super::schedule::GenerationOrder;
use super::*;
use crate::chunk_system::dag::Node;
use crate::chunk_system::dag::NodeKey;
use slotmap::Key;
use std::collections::BinaryHeap;
use std::collections::HashMap;

#[test]
fn ensure_dependency_chain_builds_multistage_chain() {
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    let last_level: ChunkLevel = HashMapType::default();
    let order = GenerationOrder::default();

    let chunk_pos = ChunkPos::new(0, 0);

    // Create a dependency node in the graph which will depend on the chain
    let dependency_task = graph
        .nodes
        .insert(Node::new(ChunkPos::new(10, 10), StagedChunkEnum::Features));

    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::None,
        ..Default::default()
    };

    // Build a chain up to Surface (Empty -> ... -> Surface)
    GenerationSchedule::ensure_dependency_chain(
        &mut graph,
        &mut queue,
        &last_level,
        &order,
        dependency_task,
        chunk_pos,
        &mut holder,
        StagedChunkEnum::Surface,
    );

    let start = (holder.current_stage as usize + 1).max(StagedChunkEnum::Empty as usize);
    let end = StagedChunkEnum::Surface as u8 as usize;

    // Ensure tasks were created, present in the DAG, and correctly chained
    for (idx, &key) in holder.tasks[..=end].iter().enumerate().skip(start) {
        assert!(!key.is_null(), "task {idx} was not created");

        let node = graph.nodes.get(key).expect("graph missing node");

        if idx == start {
            assert_eq!(node.in_degree, 0, "Start task should have 0 in_degree");
        } else {
            assert_eq!(
                node.in_degree, 1,
                "Intermediate task {idx} should have in_degree of 1"
            );
        }
    }

    // The dependency node should have its in_degree incremented
    let dep_node = graph.nodes.get(dependency_task).unwrap();
    assert_eq!(dep_node.in_degree, 1);

    // The entry task should have been queued
    let queued = queue.pop().expect("queue should have entry task");
    assert_eq!(queued.node_key(), holder.tasks[start]);
}

#[test]
fn ensure_dependency_chain_resumes_partial_chain() {
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    let last_level: ChunkLevel = HashMapType::default();
    let order = GenerationOrder::default();

    let chunk_pos = ChunkPos::new(0, 0);
    let dependency_task = graph
        .nodes
        .insert(Node::new(ChunkPos::new(10, 10), StagedChunkEnum::Features));

    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::Biomes,
        ..Default::default()
    };

    GenerationSchedule::ensure_dependency_chain(
        &mut graph,
        &mut queue,
        &last_level,
        &order,
        dependency_task,
        chunk_pos,
        &mut holder,
        StagedChunkEnum::Surface,
    );

    // Dynamically calculate the next stage after Biomes instead of guessing
    let empty = StagedChunkEnum::Empty as usize;
    let start = (holder.current_stage as usize + 1).max(empty);

    let queued = queue.pop().expect("queue should have entry task");
    assert_eq!(
        queued.node_key(),
        holder.tasks[start],
        "Should resume directly from the next stage after Biomes"
    );

    let entry_node = graph.nodes.get(queued.node_key()).unwrap();
    assert_eq!(
        entry_node.in_degree, 0,
        "Resumed task should have 0 in_degree because previous stages are already done"
    );
}

#[test]
fn ensure_dependency_chain_does_nothing_if_already_met() {
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    let last_level: ChunkLevel = HashMapType::default();
    let order = GenerationOrder::default();

    let chunk_pos = ChunkPos::new(0, 0);
    let dependency_task = graph
        .nodes
        .insert(Node::new(ChunkPos::new(10, 10), StagedChunkEnum::Features));

    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::Full,
        ..Default::default()
    };

    GenerationSchedule::ensure_dependency_chain(
        &mut graph,
        &mut queue,
        &last_level,
        &order,
        dependency_task,
        chunk_pos,
        &mut holder,
        StagedChunkEnum::Surface, // Requesting a lower stage than it currently is
    );

    // Ensure the function returned early without creating any tasks or queueing anything
    for task in &holder.tasks {
        assert!(
            task.is_null(),
            "No tasks should be created if the stage requirement is already met"
        );
    }
    assert!(queue.is_empty(), "Nothing should be queued");
}

#[test]
fn ensure_dependency_chain_respects_occupied_lock() {
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    let last_level: ChunkLevel = HashMapType::default();
    let order = GenerationOrder::default();

    let chunk_pos = ChunkPos::new(0, 0);
    let dependency_task = graph
        .nodes
        .insert(Node::new(ChunkPos::new(10, 10), StagedChunkEnum::Features));

    // Create an "occupy" node to simulate another thread/process currently working on this chunk
    let occupy_node = graph.nodes.insert(Node::new(
        ChunkPos::new(i32::MAX, i32::MAX),
        StagedChunkEnum::None,
    ));

    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::None,
        occupied: occupy_node,
        ..Default::default()
    };

    GenerationSchedule::ensure_dependency_chain(
        &mut graph,
        &mut queue,
        &last_level,
        &order,
        dependency_task,
        chunk_pos,
        &mut holder,
        StagedChunkEnum::Surface,
    );

    let start = StagedChunkEnum::Empty as usize;
    let entry_task = holder.tasks[start];

    let entry_node = graph.nodes.get(entry_task).unwrap();
    // The first task should depend on the occupy node finishing!
    assert_eq!(
        entry_node.in_degree, 1,
        "Entry task should be blocked by the occupy node"
    );

    // Therefore, the queue MUST be empty. It shouldn't fire until the occupy node drops.
    assert!(
        queue.is_empty(),
        "Task should not be queued because it is blocked by occupied status"
    );
}

#[test]
fn ensure_dependency_chain_early_return_skips_edge() {
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    let last_level = HashMapType::default();
    let order = GenerationOrder::default();

    let dependency_task = graph
        .nodes
        .insert(Node::new(ChunkPos::new(1, 1), StagedChunkEnum::Surface));

    // Create a holder that is already at the required stage (Features > Surface)
    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::Features,
        target_stage: StagedChunkEnum::Features,
        ..Default::default()
    };

    // Require 'Empty', but holder is already at 'Features'
    GenerationSchedule::ensure_dependency_chain(
        &mut graph,
        &mut queue,
        &last_level,
        &order,
        dependency_task,
        ChunkPos::new(0, 0),
        &mut holder,
        StagedChunkEnum::Empty,
    );

    let dep_node = graph.nodes.get(dependency_task).unwrap();

    // Because of the early return, the dependency_task should not have its in_degree increased
    assert_eq!(
        dep_node.in_degree, 0,
        "Dependency task should not be blocked if the neighbor is already past the required stage"
    );
}

#[test]
fn completed_proto_stage_drops_all_satisfied_tasks() {
    let mut graph = DAG::default();
    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::None,
        target_stage: StagedChunkEnum::StructureStart,
        ..Default::default()
    };

    for (stage, task) in holder.tasks[..=StagedChunkEnum::StructureStart as usize]
        .iter_mut()
        .enumerate()
        .skip(StagedChunkEnum::Empty as usize)
    {
        *task = graph.nodes.insert(Node::new(
            ChunkPos::new(0, 0),
            StagedChunkEnum::from(stage as u8),
        ));
    }

    for stage in StagedChunkEnum::Empty as usize..StagedChunkEnum::StructureStart as usize {
        graph.add_edge(holder.tasks[stage], holder.tasks[stage + 1]);
    }

    let returned_stage = StagedChunkEnum::Biomes as usize;
    for task_idx in
        (holder.current_stage as usize + 1)..=(returned_stage).min(holder.tasks.len() - 1)
    {
        if !holder.tasks[task_idx].is_null() {
            if let Some(old) = graph.nodes.remove(holder.tasks[task_idx]) {
                let mut edge = old.edge;
                while !edge.is_null() {
                    let cur = graph.edges.remove(edge).unwrap();
                    if let Some(node) = graph.nodes.get_mut(cur.to) {
                        node.in_degree -= 1;
                    }
                    edge = cur.next;
                }
            }
            holder.tasks[task_idx] = NodeKey::null();
        }
    }

    assert!(holder.tasks[StagedChunkEnum::Empty as usize].is_null());
    assert!(holder.tasks[StagedChunkEnum::Biomes as usize].is_null());
    assert!(!holder.tasks[StagedChunkEnum::StructureStart as usize].is_null());
    assert!(
        graph
            .nodes
            .get(holder.tasks[StagedChunkEnum::StructureStart as usize])
            .is_some()
    );
}

#[test]
fn cancellation_path_decrements_in_degree() {
    let mut graph = DAG::default();

    // Create a task that is waiting (in_degree = 1)
    let waiting_task_key = graph
        .nodes
        .insert(Node::new(ChunkPos::new(0, 0), StagedChunkEnum::Surface));
    let waiting_node = graph.nodes.get_mut(waiting_task_key).unwrap();
    waiting_node.in_degree = 1;

    // Create the occupy node that the task is waiting on
    let occupy_key = graph.nodes.insert(Node::new(
        ChunkPos::new(i32::MAX, i32::MAX),
        StagedChunkEnum::None,
    ));
    graph.add_edge(occupy_key, waiting_task_key);

    // Set up the chunk map to simulate an in-flight task
    let mut chunk_map = HashMap::new();
    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::Empty,
        target_stage: StagedChunkEnum::Surface,
        occupied: occupy_key,
        ..Default::default()
    };
    holder.tasks[StagedChunkEnum::Surface as usize] = waiting_task_key;
    chunk_map.insert(ChunkPos::new(0, 0), holder);

    // Simulate the cancellation logic from `work()`
    let mut nodes_to_drop = Vec::new();
    for holder in chunk_map.values_mut() {
        for task in &mut holder.tasks {
            if !task.is_null() {
                nodes_to_drop.push(*task);
                *task = NodeKey::null();
            }
        }
        if !holder.occupied.is_null() {
            nodes_to_drop.push(holder.occupied);
            holder.occupied = NodeKey::null();
        }
    }

    // Drop nodes using the proper graph edge traversal
    for node_key in nodes_to_drop {
        // Simulating the self.drop_node logic inside the test
        if let Some(old) = graph.nodes.remove(node_key) {
            let mut edge = old.edge;
            while !edge.is_null() {
                let cur = graph.edges.remove(edge).unwrap();
                if let Some(node) = graph.nodes.get_mut(cur.to) {
                    node.in_degree -= 1;
                }
                edge = cur.next;
            }
        }
    }

    // Assert that the waiting task was properly cleaned up
    assert!(
        graph.nodes.get(waiting_task_key).is_none(),
        "The waiting task should have been dropped during cancellation"
    );
}

#[test]
fn dag_drop_edge_chain_removes_all_edges() {
    let mut graph = DAG::default();
    let node1 = graph
        .nodes
        .insert(Node::new(ChunkPos::new(0, 0), StagedChunkEnum::Empty));
    let node2 = graph
        .nodes
        .insert(Node::new(ChunkPos::new(1, 0), StagedChunkEnum::Empty));

    let edge1 = graph.edges.insert(crate::chunk_system::dag::Edge::new(
        node1,
        crate::chunk_system::dag::EdgeKey::null(),
    ));
    let edge2 = graph
        .edges
        .insert(crate::chunk_system::dag::Edge::new(node2, edge1));

    assert_eq!(graph.edges.len(), 2);
    graph.drop_edge_chain(edge2);
    assert_eq!(graph.edges.len(), 0);
}

#[test]
fn dag_prune_edge_chain_removes_dead_target_edges() {
    let mut graph = DAG::default();
    let node_alive = graph
        .nodes
        .insert(Node::new(ChunkPos::new(0, 0), StagedChunkEnum::Empty));
    let node_dead = graph
        .nodes
        .insert(Node::new(ChunkPos::new(1, 0), StagedChunkEnum::Empty));

    let edge_alive = graph.edges.insert(crate::chunk_system::dag::Edge::new(
        node_alive,
        crate::chunk_system::dag::EdgeKey::null(),
    ));
    let edge_dead = graph
        .edges
        .insert(crate::chunk_system::dag::Edge::new(node_dead, edge_alive));

    // Remove node_dead from graph.nodes to simulate completed/dropped task
    graph.nodes.remove(node_dead);

    let mut head = edge_dead;
    let has_valid_task = graph.prune_edge_chain(&mut head);

    assert!(has_valid_task);
    assert_eq!(head, edge_alive);
    assert_eq!(graph.edges.len(), 1);
    assert!(graph.edges.contains_key(edge_alive));
    assert!(!graph.edges.contains_key(edge_dead));

    // Now remove node_alive as well
    graph.nodes.remove(node_alive);
    let has_valid_task = graph.prune_edge_chain(&mut head);
    assert!(!has_valid_task);
    assert!(head.is_null());
    assert_eq!(graph.edges.len(), 0);
}

#[test]
fn cancelled_out_of_range_task_clears_holder_task_slot() {
    let mut graph = DAG::default();
    let mut chunk_map = HashMap::new();
    let pos = ChunkPos::new(0, 0);

    let stage = StagedChunkEnum::Biomes;
    let node_key = graph.nodes.insert(Node::new(pos, stage));

    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::Empty,
        target_stage: StagedChunkEnum::None, // Chunk was downgraded / moved out of range
        dependency_stage: StagedChunkEnum::None,
        ..Default::default()
    };
    holder.tasks[stage as usize] = node_key;
    chunk_map.insert(pos, holder);

    // Simulate task processing loop cancellation when node.stage > effective_target
    let node = graph.nodes.get(node_key).unwrap().clone();
    let effective_target = chunk_map.get(&node.pos).map_or(StagedChunkEnum::None, |h| {
        h.target_stage.max(h.dependency_stage)
    });

    assert!(node.stage > effective_target);
    if let Some(holder) = chunk_map.get_mut(&node.pos) {
        let task_slot = &mut holder.tasks[node.stage as usize];
        if *task_slot == node_key {
            *task_slot = NodeKey::null();
        }
    }
    graph.fast_drop_node(node_key);

    let holder = chunk_map.get(&pos).unwrap();
    assert!(
        holder.tasks[stage as usize].is_null(),
        "Task slot must be null after cancellation"
    );
    assert!(
        holder.tasks.iter().all(Key::is_null),
        "All task slots must be null when idle"
    );
}

#[test]
fn terrain_worker_budget_reserves_tick_capacity() {
    for (cpus, workers) in [(1, 1), (2, 2), (3, 2), (4, 3), (8, 6), (16, 12), (64, 16)] {
        assert_eq!(GenerationSchedule::generation_threads(cpus), workers);
    }
}

#[test]
fn active_levels_share_terrain_workers() -> Result<(), &'static str> {
    let first = GenerationSchedule::generation_pool().ok_or("missing first pool")?;
    let second = GenerationSchedule::generation_pool().ok_or("missing second pool")?;
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    drop(first);
    assert_eq!(
        second.install(rayon::current_num_threads),
        second.current_num_threads()
    );
    Ok(())
}

#[test]
fn moving_inside_overlapping_views_reorders_full_chunks() -> Result<(), &'static str> {
    let sender = std::sync::Arc::new(LevelChannel::new());
    let mut loading = ChunkLoading::new(sender.clone());
    let anchor = ChunkLoading::get_level_from_view_distance(9);
    for x in [-5, 5] {
        loading.add_ticket(ChunkPos::new(x, 0), anchor);
    }
    let moving = ChunkLoading::get_level_from_view_distance(6);
    let a = ChunkPos::new(0, 0);
    let b = ChunkPos::new(1, 0);
    loading.add_ticket(a, moving);
    loading.send_change();
    let (_, initial) = sender.get().0.ok_or("missing initial levels")?;
    let rank = |levels: &ChunkLevel, pos| {
        GenerationSchedule::calc_priority(
            levels,
            &GenerationOrder::default(),
            pos,
            StagedChunkEnum::Full,
        )
    };
    assert!(rank(&initial, a) < rank(&initial, b));
    loading.add_ticket(b, moving);
    loading.remove_ticket(a, moving);
    loading.send_change();
    let (changes, current) = sender.get().0.ok_or("lost distance-only movement")?;
    assert!(changes.is_empty());
    assert!(rank(&current, b) < rank(&current, a));
    assert_eq!(current, loading.pos_level);

    // A duplicate ticket does not change the nearest source.
    loading.add_ticket(b, moving);
    loading.remove_ticket(b, moving);
    loading.send_change();
    assert_eq!(sender.get(), (None, None));

    loading.remove_ticket(b, moving);
    loading.send_change();
    let (changes, after) = sender.get().0.ok_or("lost removal")?;
    assert!(changes.is_empty());
    assert_eq!(after, loading.pos_level);
    Ok(())
}

#[test]
fn a_new_view_finishes_one_column_before_scattering_work_across_views() {
    let first = ChunkPos::new(96, 96);
    let other = ChunkPos::new(-96, -96);
    let edge = first.add_raw(5, 5);
    let mut loading = ChunkLoading::new(std::sync::Arc::new(LevelChannel::new()));
    let level = ChunkLoading::get_level_from_view_distance(11);
    loading.add_ticket(first, level);
    loading.add_ticket(other, level);
    let levels = &loading.pos_level;
    let mut order = GenerationOrder::default();
    let rank = |order: &GenerationOrder, pos, stage| {
        GenerationSchedule::calc_priority(levels, order, pos, stage)
    };

    // With distance alone, all the other centers' inner rings are ahead
    // of the last biome needed to publish the first center.
    let biomes = StagedChunkEnum::Biomes;
    let noise = StagedChunkEnum::Noise;
    assert!(rank(&order, other, noise) < rank(&order, edge, biomes));

    order.consider(levels, first.add_raw(2, 0));
    order.consider(levels, first);
    order.consider(levels, other);
    assert!(rank(&order, edge, biomes) < rank(&order, other, noise));
    assert!(rank(&order, other, noise) < rank(&order, edge, noise));

    // A forced load takes precedence even while a new player is waiting.
    order.forced.push(other);
    assert!(rank(&order, other, noise) < rank(&order, first, StagedChunkEnum::Full));
}

#[test]
fn equally_urgent_dependencies_finish_sides_before_corners() {
    let center = ChunkPos::new(-7, 12);
    let mut loading = ChunkLoading::new(std::sync::Arc::new(LevelChannel::new()));
    loading.add_ticket(center, ChunkLoading::get_level_from_view_distance(6));
    let levels = &loading.pos_level;
    let mut order = GenerationOrder::default();
    let rank = |order: &GenerationOrder, pos, stage| {
        GenerationSchedule::calc_priority(levels, order, pos, stage)
    };
    let stage = StagedChunkEnum::Features;
    let corner = center.add_raw(-1, -1);
    let side = center.add_raw(0, 1);
    // Without a pending arrival the established coordinate order still wins.
    assert!(rank(&order, corner, stage) < rank(&order, side, stage));
    order.consider(levels, center);
    for radius in 1..=3 {
        for offset in [-radius, radius] {
            for edge in [center.add_raw(offset, 0), center.add_raw(0, offset)] {
                for diagonal in [
                    center.add_raw(-radius, radius),
                    center.add_raw(radius, -radius),
                ] {
                    for phase in [StagedChunkEnum::Carvers, stage] {
                        assert!(rank(&order, edge, phase) < rank(&order, diagonal, phase));
                    }
                }
            }
        }
    }
    // A nearer ring or a more advanced stage still takes priority.
    assert!(rank(&order, corner, stage) < rank(&order, center.add_raw(0, 2), stage));
    assert!(
        rank(&order, corner, StagedChunkEnum::Carvers)
            < rank(&order, side, StagedChunkEnum::Surface)
    );
    order.forced.push(center);
    assert!(rank(&order, side, stage) < rank(&order, corner, stage));
    order.forced.push(center.add_raw(2, 0));
    assert!(rank(&order, corner, stage) < rank(&order, side, stage));
}

#[test]
fn arrivals_advance_on_completion_and_drop_expired_views() {
    let mut order = GenerationOrder::default();
    let mut holders = HashMap::new();
    let level = ChunkLoading::get_level_from_view_distance(11);
    let full = StagedChunkEnum::Full;
    let mut levels = ChunkLevel::default();
    let [first, gone, next] = [-64, 128, 64].map(|x| ChunkPos::new(x, 0));
    for pos in [first, gone, next] {
        levels.insert(pos, level);
        holders.insert(
            pos,
            ChunkHolder {
                target_stage: full,
                ..ChunkHolder::default()
            },
        );
        order.consider(&levels, pos);
    }
    let rank = |order: &GenerationOrder, pos| {
        GenerationSchedule::calc_priority(&levels, order, pos, StagedChunkEnum::Biomes)
    };
    assert!(rank(&order, first) < rank(&order, next));
    holders.remove(&gone);
    assert!(!order.advance(&holders, true));

    holders.entry(first).or_default().current_stage = full;
    assert!(order.advance(&holders, false));
    assert!(rank(&order, next) < rank(&order, first));

    holders.entry(next).or_default().target_stage = StagedChunkEnum::None;
    assert!(order.advance(&holders, true));
    assert!(rank(&order, first) < rank(&order, next));
    assert!(!order.advance(&holders, false));
}

#[test]
fn center_chunk_pyramid_prioritized_ahead_of_outer_rings() {
    let mut last_level: ChunkLevel = HashMapType::default();
    let base_center_level = 32i8;
    for dx in -10i32..=10 {
        for dz in -10i32..=10 {
            let dist = dx.abs().max(dz.abs()) as i8;
            last_level.insert(ChunkPos::new(dx, dz), base_center_level + dist);
        }
    }
    let order = GenerationOrder::default();

    let center_full = GenerationSchedule::calc_priority(
        &last_level,
        &order,
        ChunkPos::new(0, 0),
        StagedChunkEnum::Full,
    );
    let pyramid_edge_empty = GenerationSchedule::calc_priority(
        &last_level,
        &order,
        ChunkPos::new(5, 5),
        StagedChunkEnum::Empty,
    );
    let ring1_full = GenerationSchedule::calc_priority(
        &last_level,
        &order,
        ChunkPos::new(1, 0),
        StagedChunkEnum::Full,
    );
    let outer_ring_empty = GenerationSchedule::calc_priority(
        &last_level,
        &order,
        ChunkPos::new(10, 0),
        StagedChunkEnum::Empty,
    );

    // TaskHeapNode reverses Ord so smaller TaskPriority pops first from BinaryHeap.
    assert!(
        center_full < pyramid_edge_empty,
        "Higher stage (Full) in the same dependency wave must run before Empty"
    );
    assert!(
        pyramid_edge_empty < ring1_full,
        "Center chunk (0,0) dependency pyramid must precede ring-1 Full"
    );
    assert!(
        ring1_full < outer_ring_empty,
        "Inner ring Full chunks must not be preempted by outer-ring Empty tasks"
    );
}

#[test]
fn ticket_limits_match_recursive_generation_dependencies() {
    // Reference traversal starts from the target of each ticketed column.
    // Include overlapping views, a forced column and a complete removal.
    fn check(levels: &ChunkLevel) {
        let mut required: HashMapType<ChunkPos, StagedChunkEnum> = HashMapType::default();
        let mut pending: Vec<_> = levels
            .iter()
            .map(|(&p, &l)| (p, StagedChunkEnum::level_to_stage(l)))
            .collect();
        while let Some((pos, stage)) = pending.pop() {
            let entry = required.entry(pos).or_insert(StagedChunkEnum::None);
            if *entry >= stage {
                continue;
            }
            let start = *entry as u8 + 1;
            *entry = stage;
            for step in start..=stage as u8 {
                let step = StagedChunkEnum::from(step);
                for distance in 1..=step.get_direct_radius() as u8 {
                    let dep = step.get_direct_dependencies()[usize::from(distance)];
                    for &(x, z) in sculith_data::chunk_view_lut::get_chebyshev_ring(distance) {
                        pending.push((pos.add_raw(i32::from(x), i32::from(z)), dep));
                    }
                }
            }
        }
        for x in -32..=32 {
            for z in -21..=21 {
                let pos = ChunkPos::new(x, z);
                let stage = levels.get(&pos).map_or(StagedChunkEnum::None, |&level| {
                    StagedChunkEnum::level_to_stage(level)
                });
                let expected = required.get(&pos).copied().unwrap_or(StagedChunkEnum::None);
                assert_eq!(
                    GenerationSchedule::dependency_limit(levels, pos, stage),
                    expected,
                    "{pos:?}"
                );
            }
        }
    }
    let mut loading = ChunkLoading::new(std::sync::Arc::new(LevelChannel::new()));
    let view = ChunkLoading::get_level_from_view_distance(10);
    let sim = ChunkLoading::get_level_from_simulation_distance(4);
    let a = ChunkPos::new(-10, 2);
    let b = ChunkPos::new(2, -3);
    let c = ChunkPos::new(18, 3);
    loading.add_ticket(a, view);
    loading.add_ticket(b, sim);
    loading.add_force_ticket(c);
    check(&loading.pos_level);
    loading.remove_ticket(a, view);
    check(&loading.pos_level);
    loading.remove_ticket(b, sim);
    check(&loading.pos_level);
    loading.remove_force_ticket(c);
    check(&loading.pos_level);
}

mod relighting {
    use std::{
        collections::HashMap,
        io::Error,
        sync::{
            Arc, Mutex as StdMutex, PoisonError,
            atomic::{AtomicBool, Ordering::Relaxed},
        },
        time::{Duration, Instant},
    };

    use sculith_config::{
        chunk::{AnvilChunkConfig, ChunkConfig},
        lighting::LightingEngineConfig,
        world::{LevelConfig, WorldPreset},
    };
    use sculith_data::{
        Block, BlockDirection, chunk::ChunkStatus, dimension::Dimension, fluid::Fluid,
    };
    use sculith_nbt::tag::NbtTag;
    use sculith_util::{math::position::BlockPos, world_seed::Seed};
    use tempfile::TempDir;
    use tokio::{
        sync::{Mutex, mpsc, oneshot},
        time::timeout,
    };

    use crate::{
        CURRENT_MC_DATA_VERSION,
        chunk::{
            ChunkData,
            format::LightContainer,
            io::{FileIO, LoadedData},
        },
        chunk_system::{
            Cache, Chunk, ChunkPos, IOLock, StagedChunkEnum,
            worker_logic::{
                ChunkCompletion, ChunkWriteBatch, RecvChunk, io_write_work, read_chunks,
            },
        },
        generation::{
            generator::{CustomChunkGenerator, WorldGenerator},
            proto_chunk_test::stage_parity::TestBlockRegistry,
        },
        level::{Level, SyncChunk},
        tick::{ScheduledTick, TickPriority},
        world::WorldPortalExt,
        world_info::{LevelData, WorldInfoError, data_files::write_world_gen_settings},
    };

    const CHUNK: ChunkPos = ChunkPos::new(0, 0);
    const EDGE: BlockPos = BlockPos::new(15, 64, 8);
    const TIMER: BlockPos = BlockPos::new(7, 64, 8);

    fn flat_level(folder: &TempDir, chunk: ChunkConfig) -> Result<Arc<Level>, WorldInfoError> {
        let settings = LevelData::default_with_preset(Seed(0), "flat").world_gen_settings;
        write_world_gen_settings(folder.path(), &settings, CURRENT_MC_DATA_VERSION)?;
        let level = Level::from_root_folder(
            &LevelConfig {
                chunk,
                generator: WorldPreset::Flat,
                lighting: LightingEngineConfig::Default,
                generate_structures: Some(false),
                ..LevelConfig::default()
            },
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        assert!(matches!(
            level.world_gen.load().as_ref(),
            WorldGenerator::Flat(_)
        ));
        let portal: Arc<dyn WorldPortalExt> = Arc::new(TestBlockRegistry);
        level.world_portal.store(Arc::new(Some(portal)));
        Ok(level)
    }

    #[tokio::test]
    async fn moving_distant_views_leave_time_for_nearby_terrain()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::chunk_system::ChunkLoading;

        let folder = TempDir::new()?;
        let level = flat_level(&folder, ChunkConfig::Pump)?;
        let ticket = ChunkLoading::get_level_from_view_distance(7);
        let mut moving = {
            let mut loading = level
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loading.add_ticket(CHUNK, ticket);
            let first = ChunkPos::new(32, 0);
            loading.add_ticket(first, ticket);
            for i in 2..32 {
                loading.add_ticket(ChunkPos::new(i * 32, 0), ticket);
            }
            loading.send_change();
            first
        };

        // Keep the scheduler supplied with view changes while the worker must
        // still complete the dependency chain of the stationary player.
        let progress = timeout(Duration::from_secs(30), async {
            while !level.is_chunk_loaded(&CHUNK) {
                tokio::time::sleep(Duration::from_millis(1)).await;
                if level.level_channel.has_levels() {
                    continue;
                }
                let next = ChunkPos::new(moving.x, 1 - moving.y);
                let mut loading = level
                    .chunk_loading
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                loading.add_ticket(next, ticket);
                loading.remove_ticket(moving, ticket);
                loading.send_change();
                moving = next;
            }
        })
        .await;
        level.shutdown().await;
        progress?;
        Ok(())
    }

    /// Leaves its chunks without features until it is repaired, as the generator of a failed plugin does.
    #[derive(Default)]
    struct FailingGenerator {
        repaired: AtomicBool,
        attempts: StdMutex<HashMap<ChunkPos, u32>>,
    }

    impl CustomChunkGenerator for FailingGenerator {
        fn dimension(&self) -> &Dimension {
            &Dimension::OVERWORLD
        }

        fn seed(&self) -> u64 {
            0
        }

        fn step_to_features(&self, cache: &mut Cache, _block_registry: &dyn WorldPortalExt) {
            let middle = cache.chunks.len() / 2;
            let chunk = cache.chunks[middle].get_proto_chunk_mut();
            let pos = ChunkPos::new(chunk.x, chunk.z);
            let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
            *attempts.entry(pos).or_default() += 1;
            if self.repaired.load(Relaxed) {
                chunk.stage = StagedChunkEnum::Features;
            }
        }
    }

    #[tokio::test]
    async fn a_failing_generator_is_retried_slowly_and_keeps_its_neighbours()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::chunk_system::ChunkLoading;

        let folder = TempDir::new()?;
        let level = flat_level(&folder, ChunkConfig::Pump)?;
        let generator = Arc::new(FailingGenerator::default());
        level.set_world_gen(Arc::new(WorldGenerator::Custom(generator.clone())));
        let watch = || {
            let mut loading = level
                .chunk_loading
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            loading.add_ticket(CHUNK, ChunkLoading::get_level_from_view_distance(2));
            loading.send_change();
        };
        watch();

        let limit = Duration::from_secs(30);
        let started = Instant::now();
        let failed = timeout(limit, level.get_or_fetch_chunk(CHUNK, |_| ())).await?;
        assert!(failed.is_err());
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let attempts = generator
            .attempts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let passes = started.elapsed().as_secs() as u32 + 2;
        assert!(attempts.len() > 1);
        for (pos, attempts) in attempts {
            assert!(attempts <= passes, "{pos:?}: {attempts} in {passes} passes");
            assert!(!level.is_chunk_loaded(&pos));
        }

        // Every chunk was also borrowed by its failing neighbours.
        generator.repaired.store(true, Relaxed);
        for x in -2..=2 {
            for z in -2..=2 {
                let pos = CHUNK.add_raw(x, z);
                timeout(limit, async {
                    while level.get_or_fetch_chunk(pos, |_| ()).await.is_err() {}
                })
                .await?;
            }
        }
        level.shutdown().await;
        Ok(())
    }

    async fn save_uniform_full_chunk(
        level: &Level,
        light: u8,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut chunk = ChunkData::empty(CHUNK.x, CHUNK.y);
        chunk.set_block_absolute_y(15, 64, 8, Block::WATER.default_state.id);
        assert!(chunk.defer_fluid_edge(EDGE, BlockDirection::East, &Fluid::FLOWING_WATER));
        chunk.set_custom_data("sample_plugin", "marker", NbtTag::Int(42));
        chunk.fluid_ticks.schedule_tick(
            &ScheduledTick {
                delay: 7,
                position: TIMER,
                value: &Fluid::FLOWING_WATER,
                priority: TickPriority::High,
            },
            0,
        );
        let lighting = chunk
            .light_engine
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lighting.sky_light =
            vec![LightContainer::new_empty(light); chunk.section.count].into_boxed_slice();
        lighting.block_light =
            vec![LightContainer::new_empty(light); chunk.section.count].into_boxed_slice();
        level
            .chunk_saver
            .save_chunks(&level.level_folder, vec![(CHUNK, Arc::new(chunk))])
            .await?;
        level.flush_regions().await.map_err(Error::other)?;
        Ok(())
    }

    fn assert_preserved(chunk: &ChunkData) {
        assert_eq!(
            chunk.section.get_block_absolute_y(15, 64, 8),
            Some(Block::WATER.default_state.id),
        );
        assert!(chunk.has_deferred_fluid_edges());
        assert_eq!(
            chunk.get_custom_data("sample_plugin", "marker"),
            Some(NbtTag::Int(42))
        );
        let timers = chunk.fluid_ticks.to_vec();
        assert_eq!(timers.len(), 1);
        let timer = &timers[0];
        assert_eq!(timer.position, TIMER);
        assert_eq!(timer.value.id, Fluid::FLOWING_WATER.id);
        assert_eq!(timer.priority, TickPriority::High);
        assert_eq!(timer.delay, 7);
    }

    async fn load_relit(level: &Arc<Level>) -> std::io::Result<SyncChunk> {
        assert!(!level.is_chunk_loaded(&CHUNK));
        timeout(
            Duration::from_secs(30),
            level.get_or_fetch_chunk(CHUNK, Arc::clone),
        )
        .await?
    }

    #[tokio::test]
    async fn relighting_preserves_custom_data_and_fluid_work()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = TempDir::new()?;
        let level = flat_level(&folder, ChunkConfig::Pump)?;
        save_uniform_full_chunk(&level, 15).await?;

        let relit = load_relit(&level).await?;
        assert_eq!(relit.status, ChunkStatus::Full);
        assert!(relit.light_populated.load(Relaxed));
        assert_preserved(&relit);
        assert!(relit.resume_fluid_edges(BlockDirection::East, || 1));
        assert!(!relit.has_deferred_fluid_edges());
        let due = relit.fluid_ticks.step_tick();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].position, EDGE);
        assert_eq!(due[0].value.id, Fluid::FLOWING_WATER.id);
        assert!(relit.fluid_ticks.is_scheduled(TIMER, &Fluid::FLOWING_WATER));
        assert_eq!(
            relit.get_custom_data("sample_plugin", "marker"),
            Some(NbtTag::Int(42))
        );
        level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn missing_external_terrain_survives_a_checkpoint_and_reloads_after_repair()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;

        let folder = TempDir::new()?;
        let open = || flat_level(&folder, ChunkConfig::Anvil(AnvilChunkConfig::default()));
        let level = open()?;
        save_uniform_full_chunk(&level, 0).await?;
        let region = level.level_folder.region_folder.join("r.0.0.mca");
        let external = region.with_file_name("c.0.0.mcc");
        level.shutdown().await;
        drop(level);

        // Keep the location and compression marker, move the saved bytes out
        // of line, and withhold just the external payload during the first load.
        let mut image = fs::read(&region)?;
        let offset = (u32::from_be_bytes(image[..4].try_into()?) >> 8) as usize * 4096;
        let record = &mut image[offset..];
        let size = u32::from_be_bytes(record[..4].try_into()?) as usize;
        let payload = record[5..4 + size].to_vec();
        record[..4].copy_from_slice(&1u32.to_be_bytes());
        record[4] |= 0x80;
        record[5..4 + size].fill(0);
        fs::write(&region, &image)?;

        let level = open()?;
        let limit = Duration::from_secs(30);
        let result = timeout(limit, level.load_columns(vec![CHUNK])).await?;
        assert!(result.is_err());
        assert!(!level.is_chunk_loaded(&CHUNK));
        assert!(
            !level
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .terrain_readers
                .contains_key(&CHUNK)
        );
        level
            .save_regions(std::iter::once(CHUNK).collect())
            .await
            .map_err(Error::other)?;
        let saved = fs::read(&region)?;
        assert_eq!(saved[..4], image[..4]);
        assert_eq!(saved[offset..offset + 5], image[offset..offset + 5]);
        fs::write(&external, &payload)?;

        // A retry may already have started while the file was unavailable.
        let loaded = timeout(limit, async {
            loop {
                if let Ok(chunk) = level.get_or_fetch_chunk(CHUNK, Arc::clone).await {
                    break chunk;
                }
            }
        })
        .await?;
        assert_preserved(&loaded);
        level.shutdown().await;
        drop(loaded);
        drop(level);
        let reopened = open()?;
        let restored = load_relit(&reopened).await?;
        assert_preserved(&restored);
        reopened.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn saving_interrupted_relighting_keeps_custom_data_for_the_next_load()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = TempDir::new()?;
        let level = flat_level(&folder, ChunkConfig::Anvil(AnvilChunkConfig::default()))?;
        save_uniform_full_chunk(&level, 0).await?;

        let lock = IOLock::default();
        let (request, reader) = mpsc::channel(1);
        request.send(vec![CHUNK]).await?;
        drop(request);
        let (report, completion) = crossbeam::channel::bounded(1);
        read_chunks(
            Arc::new(Mutex::new(reader)),
            |loaded| report.send(loaded).is_ok(),
            level.clone(),
            lock.clone(),
        )
        .await;
        let ChunkCompletion {
            position,
            result,
            custom_data,
        } = completion.try_recv()?;
        assert_eq!(position, CHUNK);
        let RecvChunk::IO(Chunk::Proto(proto)) = result else {
            return Err(
                Error::other("dark full chunk should resume at the relighting stage").into(),
            );
        };
        assert_eq!(proto.stage, StagedChunkEnum::Features);
        let custom_data = custom_data.ok_or_else(|| Error::other("missing saved chunk data"))?;

        // Save the loader's intermediate result just as shutdown saves a staged holder.
        let (write, writer) = mpsc::channel(1);
        let (receipt, done) = oneshot::channel();
        lock.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(CHUNK, 1);
        write
            .send(ChunkWriteBatch {
                chunks: vec![(CHUNK, Chunk::Proto(proto))],
                custom_data: std::iter::once((CHUNK, custom_data)).collect(),
                completions: vec![receipt],
                clock: None,
            })
            .await
            .map_err(|_| Error::other("chunk writer stopped"))?;
        drop(write);
        io_write_work(writer, level.clone(), lock).await;
        done.await?.map_err(Error::other)?;
        level.shutdown().await;

        let reopened = flat_level(&folder, ChunkConfig::Anvil(AnvilChunkConfig::default()))?;
        let (send, mut receive) = mpsc::channel(1);
        reopened
            .chunk_saver
            .fetch_chunks(&reopened.level_folder, &[CHUNK], send)
            .await;
        let Some(LoadedData::Loaded(interrupted)) = receive.recv().await else {
            return Err(Error::other("interrupted relighting chunk did not reach disk").into());
        };
        assert_eq!(interrupted.status, ChunkStatus::Features);
        assert!(!interrupted.light_populated.load(Relaxed));
        assert_preserved(&interrupted);

        let relit = load_relit(&reopened).await?;
        assert_eq!(relit.status, ChunkStatus::Full);
        assert!(relit.light_populated.load(Relaxed));
        assert_preserved(&relit);
        reopened.shutdown().await;
        Ok(())
    }
}

#[test]
fn scheduler_tracks_overlapping_and_retired_ticket_distances() -> Result<(), &'static str> {
    use super::channel::Distances;
    use std::sync::Arc;
    let sender = Arc::new(LevelChannel::new());
    let mut loading = ChunkLoading::new(sender.clone());
    let mut actual = ChunkLevel::default();
    let anchor = ChunkLoading::get_level_from_view_distance(9);
    let moving = ChunkLoading::get_level_from_view_distance(6);
    let a = ChunkPos::new(0, 0);
    let b = ChunkPos::new(1, 0);
    let far = ChunkPos::new(100, 0);
    for x in [-5, 5, 200, 300] {
        loading.add_ticket(ChunkPos::new(x, 0), anchor);
    }
    loading.add_ticket(a, moving);
    loading.send_change();
    let (_, initial) = sender.changes().0.ok_or("missing initial ranks")?;
    initial.apply(&mut actual);
    assert_eq!(actual, loading.pos_level);
    let original = actual.clone();

    loading.add_ticket(b, moving);
    loading.remove_ticket(a, moving);
    loading.send_change();
    let (stages, ranks) = sender.changes().0.ok_or("lost rank-only update")?;
    assert!(stages.is_empty());
    assert!(
        matches!(&ranks, Distances::Patch(delta) if !delta.is_empty() && delta.len() < actual.len())
    );
    ranks.apply(&mut actual);
    assert_eq!(actual, loading.pos_level);
    assert_ne!(actual, original);

    // Several publishers can run before one scheduler drain. Both the stage
    // edges and rank deletions must describe the final view.
    loading.add_force_ticket(far);
    loading.send_change();
    loading.add_ticket(a, moving);
    loading.remove_ticket(b, moving);
    loading.send_change();
    let (change, priority) = sender.changes();
    let (stages, ranks) = change.ok_or("lost forced ticket")?;
    assert_eq!(priority, Some(vec![far]));
    assert_eq!(
        stages.get(&far),
        Some(&(StagedChunkEnum::None, StagedChunkEnum::Full))
    );
    ranks.apply(&mut actual);
    assert_eq!(actual, loading.pos_level);
    loading.remove_force_ticket(far);
    loading.send_change();
    let (change, priority) = sender.changes();
    let (stages, ranks) = change.ok_or("lost rank deletion")?;
    assert_eq!(priority, Some(Vec::new()));
    assert_eq!(
        stages.get(&far),
        Some(&(StagedChunkEnum::Full, StagedChunkEnum::None))
    );
    ranks.apply(&mut actual);
    assert_eq!(actual, original);
    assert!(!sender.has_levels());
    Ok(())
}

#[test]
fn queued_ticket_changes_match_complete_snapshots_across_table_sizes() -> Result<(), &'static str> {
    use std::sync::Arc;
    let sender = Arc::new(LevelChannel::new());
    let mut loading = ChunkLoading::new(sender.clone());
    let mut actual = ChunkLevel::default();
    let level = ChunkLoading::get_level_from_view_distance(7);
    for cycle in 0..3 {
        for n in (0..6).chain((0..6).rev()) {
            let pos = ChunkPos::new(n * 40, cycle * 10);
            if loading.ticket.contains_key(&pos) {
                loading.remove_ticket(pos, level);
            } else {
                loading.add_ticket(pos, level);
            }
            loading.send_change();
            if n % 2 == 0 {
                let (changes, ranks) = sender.changes().0.ok_or("missing scheduler update")?;
                for key in actual.keys().chain(loading.pos_level.keys()) {
                    let stage = |map: &ChunkLevel| {
                        StagedChunkEnum::level_to_stage(
                            map.get(key).copied().unwrap_or(ChunkLoading::MAX_LEVEL),
                        )
                    };
                    let pair = (stage(&actual), stage(&loading.pos_level));
                    assert_eq!(
                        changes.get(key).copied(),
                        (pair.0 != pair.1).then_some(pair)
                    );
                }
                ranks.apply(&mut actual);
                assert_eq!(actual, loading.pos_level);
            }
        }
        assert!(actual.is_empty());
    }
    Ok(())
}

#[test]
fn full_ticket_snapshots_resynchronise_after_an_independent_drain() -> Result<(), &'static str> {
    let sender = std::sync::Arc::new(LevelChannel::new());
    let mut loading = ChunkLoading::new(sender.clone());
    let level = ChunkLoading::get_level_from_view_distance(16);
    let mut actual = ChunkLevel::default();
    for x in 0..3 {
        loading.add_ticket(ChunkPos::new(50 * x, 0), level);
        loading.send_change();
        if x == 1 {
            let (_, snapshot) = sender.get().0.ok_or("missing public snapshot")?;
            assert_eq!(snapshot, loading.pos_level);
        } else {
            let (_, ranks) = sender.changes().0.ok_or("missing scheduler snapshot")?;
            ranks.apply(&mut actual);
            assert_eq!(actual, loading.pos_level);
        }
    }
    let pos = ChunkPos::new(1, 1);
    sender.set_both((HashMapType::default(), ChunkLevel::default()), vec![pos]);
    let (update, priority) = sender.changes();
    assert_eq!(priority, Some(vec![pos]));
    let (_, ranks) = update.ok_or("lost replacement")?;
    ranks.apply(&mut actual);
    assert!(actual.is_empty());
    loading.add_ticket(pos, level);
    loading.send_change();
    let (_, ranks) = sender.changes().0.ok_or("missing resync")?;
    ranks.apply(&mut actual);
    assert_eq!(actual, loading.pos_level);
    Ok(())
}

#[test]
fn removing_a_wide_ticket_does_not_wrap_the_opposite_distance() {
    let level = ChunkLoading::get_level_from_simulation_distance(43);
    let left = ChunkPos::new(-48, 0);
    let right = ChunkPos::new(48, 0);
    let mut loading = ChunkLoading::new(std::sync::Arc::new(LevelChannel::new()));
    loading.add_ticket(left, level);
    loading.add_ticket(right, level);
    loading.remove_ticket(left, level);

    assert!(!loading.pos_level.contains_key(&ChunkPos::new(-96, 0)));
    assert_eq!(loading.pos_level.get(&ChunkPos::new(0, 0)), Some(&48));
    assert_eq!(loading.pos_level.len(), 97 * 97);
    loading.remove_ticket(right, level);
    assert!(loading.pos_level.is_empty());
}

#[test]
fn view_distance_64_includes_the_generation_border_outside_the_ring_table() {
    let mut loading = ChunkLoading::new(std::sync::Arc::new(LevelChannel::new()));
    let center = ChunkPos::new(-121, 89);
    let level = ChunkLoading::get_level_from_view_distance(65);
    loading.add_ticket(center, level);
    assert_eq!(loading.pos_level.len(), 141 * 141);
    for (&pos, &distance) in &loading.pos_level {
        let radius = (pos.x - center.x).abs().max((pos.y - center.y).abs());
        assert_eq!(i32::from(distance), i32::from(level) + radius);
    }
    loading.remove_ticket(center, level);
    assert!(loading.pos_level.is_empty());
}
