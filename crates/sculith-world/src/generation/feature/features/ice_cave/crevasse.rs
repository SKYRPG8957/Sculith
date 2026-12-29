//! Two tapered branches share a footprint. Only the connected part containing
//! the origin is carved, in increasing X then Z order.
use super::{air, available, state};
use crate::generation::proto_chunk::GenerationCache;
use sculith_data::{Block, BlockId, BlockStateId, tag};
use sculith_util::{
    math::position::BlockPos,
    random::{RandomGenerator, RandomImpl},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    f32::consts::{PI, TAU},
};

const SIDES: [(i32, i32); 4] = [(0, -1), (1, 0), (0, 1), (-1, 0)];

struct Column {
    top: BlockPos,
    material: BlockStateId,
    bottom: i32,
}

type Footprint = BTreeMap<(i32, i32), Column>;

fn carvable(id: BlockStateId) -> bool {
    id.to_block_id()
        .has_tag(tag::Block::MINECRAFT_ICE_CREVASSE_REPLACEABLES)
}

fn surface<T: GenerationCache>(chunk: &T, at: BlockPos) -> Option<BlockPos> {
    if !available(chunk, at) {
        return None;
    }
    // Scan from four above to four below the previous surface, highest first.
    let mut clear = air(chunk, at.up_height(5));
    for dy in (-4..=4).rev() {
        let p = at.add(0, dy, 0);
        let block = state(chunk, p);
        if clear && carvable(block) {
            return Some(p);
        }
        clear = block.to_state().is_air();
    }
    None
}

fn branch<T: GenerationCache>(
    chunk: &T,
    random: &mut RandomGenerator,
    columns: &mut Footprint,
    origin: BlockPos,
    depth: i32,
    mut angle: f32,
) {
    let mut x = f64::from(origin.0.x);
    let mut z = f64::from(origin.0.z);
    let mut y = origin.0.y;
    let mut turn = 0.0;
    for step in 0..8 {
        x += f64::from(angle).cos();
        z += f64::from(angle).sin();
        turn = turn * 0.5 + random.next_gaussian() as f32 * random.next_f32() * 4.0;
        angle += turn * 0.05;
        let (cx, cz) = (x.floor() as i32, z.floor() as i32);
        let Some(cursor) = surface(chunk, BlockPos::new(cx, y, cz)) else {
            continue;
        };
        y = cursor.0.y;
        let taper = 1.0 - (step as f32 / 8.0) * 0.6;
        let radius = (2.0 * taper).max(0.5);
        let span = radius.ceil() as i32;
        let layers = ((depth as f32 * taper) as i32).max(1);
        for dx in -span..=span {
            for dz in -span..=span {
                if (dx * dx + dz * dz) as f32 > radius * radius {
                    continue;
                }
                let key = (cx + dx, cz + dz);
                let std::collections::btree_map::Entry::Vacant(entry) = columns.entry(key) else {
                    continue;
                };
                let Some(top) = surface(chunk, cursor.add(dx, 0, dz)) else {
                    continue;
                };
                // The cap itself is the first layer. A protected block below
                // shortens this one column without changing other profiles.
                let mut bottom = top.0.y;
                for i in 1..layers {
                    if !carvable(state(chunk, top.down_height(i))) {
                        break;
                    }
                    bottom -= 1;
                }
                entry.insert(Column {
                    top,
                    material: state(chunk, top),
                    bottom,
                });
            }
        }
    }
}

fn keep_connected(columns: &mut Footprint, origin: BlockPos) {
    let mut connected = BTreeSet::new();
    let mut pending = vec![(origin.0.x, origin.0.z)];
    while let Some((x, z)) = pending.pop() {
        let Some(column) = columns.get(&(x, z)) else {
            continue;
        };
        // Assess every steep edge against the original footprint. A column
        // touching a cliff is excluded even if a flatter path reaches it.
        if connected.contains(&(x, z))
            || SIDES.iter().any(|&(dx, dz)| {
                columns
                    .get(&(x + dx, z + dz))
                    .is_some_and(|other| other.top.0.y.abs_diff(column.top.0.y) > 1)
            })
        {
            continue;
        }
        connected.insert((x, z));
        pending.extend(SIDES.map(|(dx, dz)| (x + dx, z + dz)));
    }
    columns.retain(|key, _| connected.contains(key));
}

fn barrier(id: BlockStateId) -> bool {
    // The carvable tag is a small subset of the fluid barrier tag.
    carvable(id)
        || id
            .to_block_id()
            .has_tag(tag::Block::MINECRAFT_BLOCKS_FLUID_FLOW)
}

fn can_seal<T: GenerationCache>(chunk: &T, column: &Column, water_y: i32) -> bool {
    let accepts = |p: BlockPos| {
        if !available(chunk, p) {
            return false;
        }
        let block = state(chunk, p);
        block.to_state().is_air() || block.to_block_id() == BlockId::WATER || barrier(block)
    };
    if column.bottom > water_y {
        return true;
    }
    let at = |y| BlockPos::new(column.top.0.x, y, column.top.0.z);
    accepts(at(column.bottom - 1))
        && (column.bottom..=water_y)
            .all(|y| SIDES.iter().all(|&(x, z)| accepts(at(y).add(x, 0, z))))
}

fn seal<T: GenerationCache>(chunk: &mut T, edge: BlockPos, material: BlockStateId, wet: bool) {
    if !available(chunk, edge) {
        return;
    }
    let id = state(chunk, edge);
    if id.to_state().is_air() && (wet || id.to_block_id() != BlockId::AIR) {
        chunk.set_block_state(&edge.0, material.to_state());
    }
}

fn carve<T: GenerationCache>(chunk: &mut T, columns: &Footprint, column: &Column, water_y: i32) {
    let (x, z) = (column.top.0.x, column.top.0.z);
    let mut changed = false;
    for y in (column.bottom..=column.top.0.y).rev() {
        let pos = BlockPos::new(x, y, z);
        let wet = y <= water_y;
        if !wet
            && SIDES.iter().any(|&(dx, dz)| {
                !chunk
                    .get_fluid_and_fluid_state(&pos.add(dx, 0, dz).0)
                    .1
                    .is_empty
            })
        {
            break;
        }
        for (dx, dz) in SIDES {
            if !columns
                .get(&(x + dx, z + dz))
                .is_some_and(|other| (other.bottom..=other.top.0.y).contains(&y))
            {
                seal(chunk, pos.add(dx, 0, dz), column.material, wet);
            }
        }
        let fill = if wet {
            Block::WATER.default_state
        } else {
            Block::AIR.default_state
        };
        chunk.set_block_state(&pos.0, fill);
        if wet && y == column.bottom {
            seal(chunk, pos.down(), column.material, true);
        }
        changed = true;
    }
    if changed {
        chunk.set_block_state(&column.top.0, Block::BRITTLE_ICE.default_state);
    }
}

pub(super) fn place<T: GenerationCache>(
    chunk: &mut T,
    random: &mut RandomGenerator,
    pos: BlockPos,
) -> bool {
    let depth = random.next_inbetween_i32(6, 10);
    if pos.0.y <= i32::from(chunk.bottom_y()) + depth {
        return false;
    }
    let angle = random.next_f32() * TAU;
    let fill_depth = random.next_inbetween_i32(4, 6);
    let mut columns = Footprint::new();
    for direction in [angle, angle + PI] {
        branch(chunk, random, &mut columns, pos, depth, direction);
    }
    keep_connected(&mut columns, pos);
    if columns.len() < 10 {
        return false;
    }
    let water_y = columns
        .values()
        .fold(pos.0.y - fill_depth, |level, column| {
            level.min(column.top.0.y - 1)
        });
    // Do not open an unsealable edge into an absent chunk, protected block
    // or a different fluid. Only air may be plugged with the original rock.
    if !columns
        .values()
        .all(|column| can_seal(chunk, column, water_y))
    {
        return false;
    }
    for column in columns.values() {
        carve(chunk, &columns, column, water_y);
    }
    true
}
