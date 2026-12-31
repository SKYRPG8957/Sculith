//! Works out what each entity can touch in its next tick and orders the ticks that can touch the
//! same things. The others run in parallel, which gives the same result as ticking the whole list
//! in order.
//!
//! A tick claims 16-block columns that contain the centre of every body it can touch. Ticks that
//! can meet, or that can both touch a third entity, player or block, share a column. The later
//! one in the list then waits for the earlier one.

use std::{sync::Arc, time::Duration};

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use sculith_data::{Block, attributes::Attributes, entity::EntityType, tag, tag::Taggable};
use sculith_util::math::{
    boundingbox::BoundingBox, get_section_cord, position::BlockPos, vector2::Vector2,
    vector3::Vector3,
};

use sculith_config::world::EntityIslandsConfig;
use sculith_world::chunk::CHUNK_WIDTH;

use super::tick_graph::{GraphBuilder, TickGraph};
use crate::block::blocks::redstone::SIGNAL_MAX;
use crate::entity::{
    DelayedLeash, Entity, EntityBase, PUSH_STRENGTH,
    mob::{Mob, neutral::DEATH_NOTICE_RANGE_XZ},
    player::Player,
    tnt::TNTEntity,
    vehicle::minecart::MinecartEntity,
};
use crate::plugin::api::events::entity::{
    entity_breed::EntityBreedEvent, entity_target::EntityTargetEvent,
    entity_toggle_sit::EntityToggleSitEvent, pig_zombie_anger::PigZombieAngerEvent,
};
use crate::plugin::{
    api::events::vehicle::vehicle_update::VehicleUpdateEvent, server::packet::PacketSentEvent,
};
use crate::server::Server;
use crate::world::World;

/// Reach of same-tick neighbour updates: a full wire line, the powered block and one component.
const BLOCK_UPDATE_REACH: f64 = SIGNAL_MAX as f64 + 2.0;

/// How far a victim can act when a tick hurts it: game events reach listeners this far away.
/// [`Mob::reaction_reach`] reports mobs that act further.
const REACTION_REACH: f64 = 16.0;

/// Distance from the edge to the centre of the widest body that claims cover without help.
const BODY_MARGIN: f64 = 4.0;

/// Every tick checks each wider body, so more of them are not worth planning for.
const MAX_WIDE_BODIES: usize = 64;

/// Largest speed one `Entity.push` adds.
const PUSH_SPEED: f64 = PUSH_STRENGTH * std::f64::consts::SQRT_2;

/// Extra motion covered by the contact block scan.
const SCAN_SLACK: f64 = 0.5;

// Larger regions retain the conservative contact-write fallback.
const MAX_CONTACT_SECTIONS: i64 = 64;
const MAX_CONTACT_BLOCKS: usize = 4096;

const MIN_PARALLEL_ENTITIES: usize = 16;

/// Failed plans in a row that can be chance, like a tick that the system interrupted.
const TOLERATED_FAILURES: u32 = 2;
/// Entities tick without plans for this many times as long as the last one wasted.
const PAUSE_PER_LOSS: u32 = 500;
/// A plan has to finish in this share of the time its ticks took altogether. They would take less
/// one after another, because threads slow each other down: about 1.4 times with three of them.
const MAX_SHARE: f64 = 0.7;

/// Rough cost of a mob's tick compared to that of an item, orb or projectile.
const MOB_COST: u64 = 8;

/// Side of a claimed column in blocks.
const COLUMN_SIZE: f64 = 16.0;
/// Columns along a side of a tile, so that a 64-bit mask holds a tile.
const TILE_COLUMNS: i32 = 8;
/// Largest number of tiles in one claim. A tick that needs more runs alone.
const MAX_TILES: i64 = 64;
/// Shared claims a tile keeps. Later ones exclude each other, which bounds the planning work.
const MAX_SHARED_CLAIMS: usize = 64;

/// Stops planning for a while when it does not pay off, as for ticks that all touch each other or
/// that take less time than planning them.
#[derive(Default)]
pub(super) struct Schedule {
    /// Plans in a row that did not pay off.
    failures: u32,
    /// How long entities still tick one after another before the next plan.
    pause: Duration,
}

impl Schedule {
    pub(super) const fn should_plan(&self, entity_count: usize) -> bool {
        entity_count >= MIN_PARALLEL_ENTITIES && self.pause.is_zero()
    }

    /// Records a tick without a plan and the time its entities took.
    pub(super) const fn record_pause(&mut self, elapsed: Duration) {
        self.pause = self.pause.saturating_sub(elapsed);
    }

    /// Records the time spent on a plan, and if it was worth running, how long that took and how
    /// long its ticks took altogether.
    pub(super) fn record_plan(&mut self, planning: Duration, run: Option<(Duration, Duration)>) {
        let (elapsed, ticks) = run.unwrap_or_default();
        let elapsed = planning + elapsed;
        if elapsed < ticks.mul_f64(MAX_SHARE) {
            *self = Self::default();
            return;
        }
        self.failures = self.failures.saturating_add(1);
        if self.failures > TOLERATED_FAILURES {
            let loss = planning.max(elapsed.saturating_sub(ticks));
            self.pause = loss.saturating_mul(PAUSE_PER_LOSS);
        }
    }
}

/// A plugin listens to an event an entity tick can fire: targeting, breeding, anger, or a
/// sit order dropped on damage. Its handler may touch anything, so the tick runs in list order.
#[must_use]
pub fn plugins_observe_entity_ticks(server: &Server) -> bool {
    let plugins = &server.plugin_manager;
    plugins.has_handlers::<EntityTargetEvent>()
        || plugins.has_handlers::<EntityBreedEvent>()
        || plugins.has_handlers::<PigZombieAngerEvent>()
        || plugins.has_handlers::<EntityToggleSitEvent>()
}

/// What one entity can read or change next tick. Heights are not used: claims cover whole columns.
#[derive(Clone, Debug)]
pub struct TickReach {
    /// Space it can occupy during the tick.
    pub body: BoundingBox,
    /// Touches entities and players whose body overlaps this.
    pub entities: BoundingBox,
    pub block_reads: BoundingBox,
    pub block_writes: Option<BoundingBox>,
    /// Can act anywhere in the world.
    pub global: bool,
    /// Entities and players touched at any distance.
    pub links: Vec<i32>,
}

impl TickReach {
    /// Anything within `radius` of the box.
    #[must_use]
    pub fn conservative(bounding_box: &BoundingBox, radius: f64, links: Vec<i32>) -> Self {
        let body = bounding_box.expand_all(radius);
        let block_writes = body.expand_all(BLOCK_UPDATE_REACH);
        Self {
            body,
            entities: body,
            block_reads: block_writes,
            block_writes: Some(block_writes),
            global: false,
            links,
        }
    }
}

/// Reach of an audited entity, as distances from its body.
#[derive(Clone, Debug)]
pub struct AuditedReach {
    pub bounding_box: BoundingBox,
    /// Horizontal and vertical distance it can move by itself.
    pub motion: (f64, f64),
    pub entities: f64,
    pub players: f64,
    pub block_reads: f64,
    /// Area where block changes make it recompute its path.
    pub route: Option<BoundingBox>,
    pub changes_blocks: bool,
    pub global: bool,
    pub links: Vec<i32>,
}

impl AuditedReach {
    /// Flags blocks it can touch that change or teleport on contact.
    pub fn scan_contact_blocks(&mut self, world: &World) {
        let area = self
            .bounding_box
            .expand(
                self.motion.0 + SCAN_SLACK,
                self.motion.1 + SCAN_SLACK,
                self.motion.0 + SCAN_SLACK,
            )
            // Blocks stepped and landed on.
            .expand_towards(0.0, -1.0, 0.0);
        let blocks = (|| {
            let x = cells_of(area.min.x, area.max.x, 1.0)?;
            let y = cells_of(area.min.y, area.max.y, 1.0)?;
            let z = cells_of(area.min.z, area.max.z, 1.0)?;
            cell_count(&x)?
                .checked_mul(cell_count(&y)?)?
                .checked_mul(cell_count(&z)?)
        })();
        if blocks.is_none_or(|blocks| blocks > MAX_CONTACT_BLOCKS) {
            self.global = true;
            return;
        }
        let (min, max) = (area.min_block_pos().0, area.max_block_pos().0);
        for x in get_section_cord(min.x)..=get_section_cord(max.x) {
            for z in get_section_cord(min.z)..=get_section_cord(max.z) {
                for y in get_section_cord(min.y.max(world.get_bottom_y()))
                    ..=get_section_cord(max.y.min(world.get_top_y()))
                {
                    if !contact_section_may_change_blocks(world, x, y, z) {
                        continue;
                    }
                    let start = Vector3::new(x, y, z) * CHUNK_WIDTH as i32;
                    let end = start.add_raw(
                        CHUNK_WIDTH as i32 - 1,
                        CHUNK_WIDTH as i32 - 1,
                        CHUNK_WIDTH as i32 - 1,
                    );
                    for x in min.x.max(start.x)..=max.x.min(end.x) {
                        for y in min.y.max(start.y)..=max.y.min(end.y) {
                            for z in min.z.max(start.z)..=max.z.min(end.z) {
                                let block = world.get_block(&BlockPos::new(x, y, z));
                                if block.id == Block::END_GATEWAY.id {
                                    self.global = true;
                                } else if changes_on_contact(block) {
                                    self.changes_blocks = true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Blocks whose contact, step or landing callbacks change blocks or change dimension.
fn changes_on_contact(block: &Block) -> bool {
    block.has_tag(&tag::Block::MINECRAFT_PRESSURE_PLATES)
        || [
            &Block::DETECTOR_RAIL,
            &Block::TRIPWIRE,
            &Block::REDSTONE_ORE,
            &Block::DEEPSLATE_REDSTONE_ORE,
            &Block::BIG_DRIPLEAF,
            &Block::TURTLE_EGG,
            &Block::POWDER_SNOW,
            &Block::SCULK_SHRIEKER,
            &Block::SCULK_SENSOR,
            &Block::CALIBRATED_SCULK_SENSOR,
            &Block::LILY_PAD,
            &Block::FARMLAND,
            &Block::NETHER_PORTAL,
            &Block::END_PORTAL,
        ]
        .iter()
        .any(|candidate| candidate.id == block.id)
}

pub enum EntityReach {
    Audited(AuditedReach),
    Conservative(TickReach),
}

impl EntityReach {
    #[must_use]
    pub fn of(entity: &dyn EntityBase, outliers: &Outliers, config: &EntityIslandsConfig) -> Self {
        if let Some(reach) = entity.audited_reach() {
            return Self::Audited(reach);
        }
        let base = entity.get_entity();
        let mob = entity.get_mob();
        let body = base.bounding_box.load();
        let movement =
            base.velocity.load().length() + mob.map_or(0.0, Mob::additional_tick_movement);
        let hits = movement + config.unaudited_reach;
        let follow_range = entity.get_living_entity().map_or(0.0, |living| {
            living
                .get_attribute_value(&Attributes::FOLLOW_RANGE)
                .max(0.0)
        });
        let radius = hits + follow_range;
        let mut reach = TickReach::conservative(&body, radius, links_of(entity));
        // Block changes already claim the room for a shorter reaction.
        let reaction =
            if follow_range + BLOCK_UPDATE_REACH < outliers.furthest_reaction + BODY_MARGIN {
                outliers.reaction_near(&body, hits)
            } else {
                REACTION_REACH
            };
        let players = mob.map_or(0.0, |mob| movement + mob.player_tick_range());
        reach.entities = body.expand_all(radius.max(hits + reaction).max(players));
        // Commands, blast power and chained block effects can exceed the configured margins.
        let any = entity.cast_any();
        reach.global = mob.is_some_and(Mob::has_global_tick_reach)
            || any
                .downcast_ref::<TNTEntity>()
                .is_some_and(TNTEntity::is_about_to_explode)
            || any
                .downcast_ref::<MinecartEntity>()
                .is_some_and(MinecartEntity::has_global_tick_reach);
        Self::Conservative(reach)
    }

    fn links(&self) -> &[i32] {
        match self {
            Self::Audited(reach) => &reach.links,
            Self::Conservative(reach) => &reach.links,
        }
    }
}

/// Vehicle, passengers, leash holder, owner, target and recent attackers.
#[must_use]
pub fn links_of(entity: &dyn EntityBase) -> Vec<i32> {
    let base = entity.get_entity();
    let mut links: Vec<i32> = base
        .passengers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|passenger| passenger.get_entity().entity_id)
        .collect();
    for other in [base.get_vehicle(), base.get_leash_holder()]
        .into_iter()
        .flatten()
    {
        links.push(other.get_entity().entity_id);
    }
    if let Some(DelayedLeash::Entity(uuid)) = *base
        .delayed_leash
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        let world = base.world.load();
        links.extend(
            world
                .get_entity_by_uuid(uuid)
                .map(|holder| holder.get_entity().entity_id)
                .or_else(|| {
                    world
                        .get_player_by_uuid(uuid)
                        .map(|player| player.entity_id())
                }),
        );
    }
    if let Some(owner) = entity.get_owner_entity() {
        links.push(owner.get_entity().entity_id);
    }
    if let Some(fish) = entity.get_mob().and_then(|mob| mob.as_schooling_fish())
        && let Some(leader) = fish.leader()
    {
        links.push(leader.get_entity().entity_id);
    }
    if let Some(mob) = entity.get_mob() {
        links.extend(mob.tick_links());
        if let Some(target) = mob.get_mob_entity().get_target() {
            links.push(target.get_entity().entity_id);
        }
    }
    if let Some(living) = entity.get_living_entity() {
        // Kill credit on death.
        links.extend(
            living
                .get_last_hurt_by_player()
                .map(|player| player.entity_id()),
        );
        links.extend(living.get_last_hurt_by_mob_id().filter(|id| *id != 0));
    }
    links
}

/// Entities and players, ticking or not, that need more room than the usual margins.
#[derive(Default)]
pub struct Outliers {
    /// Furthest reaction to a hit among the bodies centred in each column.
    reactions: FxHashMap<(i32, i32), f64>,
    furthest_reaction: f64,
    /// Bodies whose centre can lie more than [`BODY_MARGIN`] behind their edge.
    wide: Vec<BoundingBox>,
}

impl Outliers {
    pub(super) fn among(entities: &[Arc<dyn EntityBase>], players: &[Arc<Player>]) -> Self {
        let found: Vec<_> = entities
            .par_iter()
            .filter_map(|entity| {
                let reaction = entity.get_mob().map_or(0.0, Mob::reaction_reach);
                let body = entity.get_entity().bounding_box.load();
                (reaction > REACTION_REACH || is_wide(&body)).then_some((body, reaction))
            })
            .collect();
        let mut outliers = Self::default();
        for (body, reaction) in found {
            outliers.add(body, reaction);
        }
        for player in players {
            // Neutral mobs forget a player that dies.
            outliers.add(
                player.get_entity().bounding_box.load(),
                DEATH_NOTICE_RANGE_XZ,
            );
        }
        outliers
    }

    fn add(&mut self, body: BoundingBox, reaction: f64) {
        if is_wide(&body) {
            self.wide.push(body);
        }
        if reaction > REACTION_REACH {
            let furthest = self.reactions.entry(center_column(&body)).or_default();
            *furthest = furthest.max(reaction);
            self.furthest_reaction = self.furthest_reaction.max(reaction);
        }
    }

    /// How far a body within `distance` of `area` can act when it is hurt.
    fn reaction_near(&self, area: &BoundingBox, distance: f64) -> f64 {
        let area = area.expand_all(distance + BODY_MARGIN);
        Columns::under(&area, COLUMN_SIZE).map_or(self.furthest_reaction, |columns| {
            columns
                .iter()
                .filter_map(|column| self.reactions.get(&column))
                .copied()
                .fold(REACTION_REACH, f64::max)
        })
    }
}

fn width(body: &BoundingBox) -> f64 {
    (body.max.x - body.min.x).max(body.max.z - body.min.z)
}

fn is_wide(body: &BoundingBox) -> bool {
    width(body) > 2.0 * BODY_MARGIN
}

/// An entity's reach and the surroundings that bound it, read before any entity moves.
pub(super) struct Report {
    #[cfg(debug_assertions)]
    entity_id: i32,
    reach: EntityReach,
    /// Room around each linked body, or the id of one that is not in the world.
    links: Vec<Result<BoundingBox, i32>>,
    /// The tick changes no blocks unless an earlier one places a detector rail here.
    rail: Option<BoundingBox>,
    living: bool,
    cost: u64,
}

impl Report {
    pub(super) fn of(
        world: &World,
        entity: &dyn EntityBase,
        outliers: &Outliers,
        config: &EntityIslandsConfig,
    ) -> Self {
        let reach = EntityReach::of(entity, outliers, config);
        let links = reach
            .links()
            .iter()
            .map(|&id| {
                let linked = world.get_entity_by_id(id).ok_or(id)?;
                let linked = linked.get_entity();
                let margin = config.unaudited_reach + linked.velocity.load().length();
                Ok(linked.bounding_box.load().expand_all(margin))
            })
            .collect();
        Self {
            #[cfg(debug_assertions)]
            entity_id: entity.get_entity().entity_id,
            links,
            rail: missing_rail(world, entity, &reach),
            living: entity.get_living_entity().is_some(),
            cost: if entity.get_mob().is_some() {
                MOB_COST
            } else {
                1
            },
            reach,
        }
    }
}

/// Where a chest cart would have to find a detector rail to change blocks. Its tick does not run
/// Entity's general contact callbacks and only activates the rail inspected before movement.
fn missing_rail(
    world: &World,
    entity: &dyn EntityBase,
    reach: &EntityReach,
) -> Option<BoundingBox> {
    let base = entity.get_entity();
    if base.entity_type != &EntityType::CHEST_MINECART
        || !entity.cast_any().is::<MinecartEntity>()
        || !reach.links().is_empty()
        || world.server.upgrade().is_some_and(|server| {
            server.plugin_manager.has_handlers::<VehicleUpdateEvent>()
                || server.plugin_manager.has_handlers::<PacketSentEvent>()
        })
    {
        return None;
    }
    let pos = BlockPos::floored_v(base.pos.load());
    let inactive = world.level.is_chunk_loaded(&pos.chunk_position())
        && [pos, pos.down()]
            .iter()
            .all(|pos| world.get_block(pos).id != Block::DETECTOR_RAIL.id);
    inactive.then(|| BoundingBox::from_block(&pos))
}

/// Orders the ticks behind `reports`, which are in list order. `None` if running them one after
/// another is not much slower.
pub(super) fn plan(
    world: &World,
    reports: Vec<Report>,
    outliers: &Outliers,
    config: &EntityIslandsConfig,
) -> Option<TickPlan> {
    if outliers.wide.len() > MAX_WIDE_BODIES {
        return None;
    }
    let mut planner = Planner::new(world, outliers, config);
    for report in reports {
        planner.add(report);
    }
    let plan = planner.finish();
    plan.graph.is_worth_running().then_some(plan)
}

pub(super) struct TickPlan {
    graph: TickGraph,
    #[cfg(debug_assertions)]
    claims: Vec<Arc<TickClaims>>,
}

impl TickPlan {
    /// Calls `tick` with each index into the planned list. Returns how long the calls took
    /// altogether.
    pub(super) fn run(self, tick: impl Fn(usize) + Sync) -> Duration {
        #[cfg(debug_assertions)]
        let tick = |index: usize| {
            let outer = TICKING.replace(Some(self.claims[index].clone()));
            tick(index);
            TICKING.set(outer);
        };
        self.graph.run(tick)
    }
}

struct Planner<'a> {
    world: &'a World,
    outliers: &'a Outliers,
    config: &'a EntityIslandsConfig,
    graph: GraphBuilder,
    tiles: FxHashMap<(i32, i32), Tile>,
    /// Last tick with a link to each id that is not in the world.
    absent: FxHashMap<i32, u32>,
    herd: Herd,
    /// Chunk sections seen so far, and whether contact with their blocks can change blocks.
    sections: FxHashMap<(i32, i32, i32), bool>,
    /// Number of ticks so far that run alone, each of which can have done anything.
    alone: u32,
    /// Columns of the tick being added.
    claims: Vec<(Columns, Access)>,
    #[cfg(debug_assertions)]
    recorded: Vec<Arc<TickClaims>>,
}

/// How a tick uses columns. Ticks that change blocks exclude all others. The rest exclude each
/// other only around the entities they touch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    ChangeBlocks,
    ReadBlocks,
    TouchEntities,
}

/// The claims on a tile's columns that a later tick may have to wait for.
#[derive(Default)]
struct Tile {
    /// Value of [`Planner::alone`] when the claims were made.
    era: u32,
    blocks: Claims,
    entities: Claims,
    /// Columns where unaudited ticks touch entities, and how many such ticks touch the tile.
    unaudited: u64,
    unaudited_ticks: u32,
}

/// Masks of columns, each with the tick that claimed them.
#[derive(Default)]
struct Claims {
    /// The last exclusive claim of each column, so the masks do not overlap.
    exclusive: Vec<(u64, u32)>,
    /// Shared claims since then.
    shared: Vec<(u64, u32)>,
}

impl Claims {
    fn clear(&mut self) {
        self.exclusive.clear();
        self.shared.clear();
    }

    fn exclude(&mut self, columns: u64, tick: u32, graph: &mut GraphBuilder) {
        for claims in [&mut self.exclusive, &mut self.shared] {
            claims.retain_mut(|(claimed, earlier)| {
                if *claimed & columns != 0 {
                    graph.wait_for(*earlier);
                }
                *claimed &= !columns;
                *claimed != 0
            });
        }
        self.exclusive.push((columns, tick));
    }

    fn share(&mut self, columns: u64, tick: u32, graph: &mut GraphBuilder) {
        if self.shared.len() >= MAX_SHARED_CLAIMS {
            self.exclude(columns, tick, graph);
            return;
        }
        for &(claimed, earlier) in &self.exclusive {
            if claimed & columns != 0 {
                graph.wait_for(earlier);
            }
        }
        self.shared.push((columns, tick));
    }
}

impl<'a> Planner<'a> {
    fn new(world: &'a World, outliers: &'a Outliers, config: &'a EntityIslandsConfig) -> Self {
        Self {
            world,
            outliers,
            config,
            graph: GraphBuilder::default(),
            tiles: FxHashMap::default(),
            absent: FxHashMap::default(),
            herd: Herd::default(),
            sections: FxHashMap::default(),
            alone: 0,
            claims: Vec::new(),
            #[cfg(debug_assertions)]
            recorded: Vec::new(),
        }
    }

    fn add(&mut self, report: Report) {
        let (reach, unaudited) = match report.reach {
            EntityReach::Conservative(mut reach) => {
                if report.rail.is_some_and(|rail| !self.changed_before(&rail)) {
                    reach.block_writes = None;
                }
                (reach, true)
            }
            EntityReach::Audited(audited) => (self.bound(&audited, report.living), false),
        };
        if reach.global || self.collect_claims(&reach, &report.links).is_none() {
            self.claims.clear();
            self.graph.push_alone(report.cost);
            self.alone += 1;
        } else {
            let tick = self.graph.push(report.cost);
            for id in report.links.iter().filter_map(|link| link.as_ref().err()) {
                if let Some(earlier) = self.absent.insert(*id, tick) {
                    self.graph.wait_for(earlier);
                }
            }
            for index in 0..self.claims.len() {
                let (columns, access) = self.claims[index];
                self.claim(tick, columns, access, unaudited);
            }
        }
        #[cfg(debug_assertions)]
        self.recorded.push(Arc::new(TickClaims {
            entity_id: report.entity_id,
            columns: self
                .claims
                .iter()
                .filter(|(_, access)| *access != Access::ReadBlocks)
                .map(|(columns, _)| *columns)
                .collect(),
            absent: report.links.into_iter().filter_map(Result::err).collect(),
        }));
    }

    /// Bounds an audited tick by what earlier ones can have done to the entity. They can push it,
    /// and an unaudited one can throw it. What later ticks do changes only its next tick.
    fn bound(&mut self, audited: &AuditedReach, living: bool) -> TickReach {
        let throws = self.unaudited_before(&audited.bounding_box);
        let mut extra = if throws > 0 {
            self.config.knockback_reach
        } else {
            0.0
        };
        if living {
            let pushes = self.herd.touching(&audited.bounding_box);
            extra += PUSH_SPEED * f64::from(pushes.saturating_add(throws));
        }
        let body = grown_body(audited, extra);
        if living {
            self.herd.add(&body);
        }
        let contact = contact_blocks(&body);
        let changes_blocks = audited.changes_blocks
            || self.changed_before(&contact)
            || (extra > SCAN_SLACK
                && contact_may_change_blocks(self.world, &contact, &mut self.sections));
        let block_reads = body.expand_all(audited.block_reads);
        TickReach {
            entities: body.expand_all(audited.entities.max(audited.players)),
            block_reads: audited
                .route
                .as_ref()
                .map_or(block_reads, |route| union(&block_reads, route)),
            block_writes: changes_blocks.then(|| body.expand_all(BLOCK_UPDATE_REACH)),
            global: audited.global,
            links: Vec::new(),
            body,
        }
    }

    /// Lists the columns `reach` needs. `None` if there are too many.
    fn collect_claims(
        &mut self,
        reach: &TickReach,
        links: &[Result<BoundingBox, i32>],
    ) -> Option<()> {
        self.claims.clear();
        let bodies = reach.entities.expand(BODY_MARGIN, 0.0, BODY_MARGIN);
        let entities = Columns::under(&bodies, COLUMN_SIZE)?;
        // Also covers the entities, to meet the ticks that claim only blocks.
        let reads = entities.merge(Columns::under(&reach.block_reads, COLUMN_SIZE)?)?;
        let (main, access) = if let Some(writes) = &reach.block_writes {
            let writes = Columns::under(writes, COLUMN_SIZE)?;
            (entities.merge(writes)?, Access::ChangeBlocks)
        } else {
            (entities, Access::TouchEntities)
        };
        self.claims.push((main, access));
        if access == Access::TouchEntities || !main.contains(reads) {
            self.claims.push((reads, Access::ReadBlocks));
        }
        let wide = self
            .outliers
            .wide
            .iter()
            .filter(|body| overlaps(&bodies, body));
        for body in links
            .iter()
            .filter_map(|link| link.as_ref().ok())
            .chain(wide)
        {
            let columns = Columns::under(body, COLUMN_SIZE)?;
            if !main.contains(columns) {
                self.claims.push((columns, access));
                if access == Access::TouchEntities {
                    self.claims.push((columns, Access::ReadBlocks));
                }
            }
        }
        Some(())
    }

    fn claim(&mut self, tick: u32, columns: Columns, access: Access, unaudited: bool) {
        for position in columns.tiles() {
            let mask = columns.mask(position);
            let tile = self.tiles.entry(position).or_default();
            if tile.era != self.alone {
                // The tick that ran alone since then already waits for these.
                tile.era = self.alone;
                tile.blocks.clear();
                tile.entities.clear();
            }
            match access {
                Access::ChangeBlocks => tile.blocks.exclude(mask, tick, &mut self.graph),
                Access::ReadBlocks => tile.blocks.share(mask, tick, &mut self.graph),
                Access::TouchEntities => tile.entities.exclude(mask, tick, &mut self.graph),
            }
            if unaudited && access != Access::ReadBlocks {
                tile.unaudited |= mask;
                tile.unaudited_ticks += 1;
            }
        }
    }

    /// Upper bound of earlier unaudited ticks that touch entities in `area`.
    fn unaudited_before(&self, area: &BoundingBox) -> u32 {
        Columns::under(area, COLUMN_SIZE).map_or(u32::MAX, |columns| {
            let ticks = columns.tiles().filter_map(|position| {
                let tile = self.tiles.get(&position)?;
                (tile.unaudited & columns.mask(position) != 0).then_some(tile.unaudited_ticks)
            });
            self.alone + ticks.sum::<u32>()
        })
    }

    /// Whether an earlier tick can have changed blocks in `area`.
    fn changed_before(&self, area: &BoundingBox) -> bool {
        self.alone > 0
            || Columns::under(area, COLUMN_SIZE).is_none_or(|columns| {
                columns.tiles().any(|position| {
                    let mask = columns.mask(position);
                    self.tiles.get(&position).is_some_and(|tile| {
                        let mut claims = tile.blocks.exclusive.iter();
                        claims.any(|(claimed, _)| claimed & mask != 0)
                    })
                })
            })
    }

    fn finish(self) -> TickPlan {
        TickPlan {
            graph: self.graph.finish(),
            #[cfg(debug_assertions)]
            claims: self.recorded,
        }
    }
}

/// How many audited animals can push others in each column.
#[derive(Default)]
struct Herd {
    /// Counts for columns of [`Self::COLUMN_SIZE`].
    near: FxHashMap<(i32, i32), u32>,
    /// Counts for full columns, which keep animals cheap that a crowd can push far.
    far: FxHashMap<(i32, i32), u32>,
}

impl Herd {
    const COLUMN_SIZE: f64 = 4.0;

    fn add(&mut self, body: &BoundingBox) {
        let (counts, size) = if width(body) > 2.0 * COLUMN_SIZE {
            (&mut self.far, COLUMN_SIZE)
        } else {
            (&mut self.near, Self::COLUMN_SIZE)
        };
        // An animal that needs too many columns runs alone, which counts as a push anyway.
        for column in Columns::under(body, size)
            .into_iter()
            .flat_map(Columns::iter)
        {
            *counts.entry(column).or_default() += 1;
        }
    }

    /// Upper bound of the animals added so far that can touch `body`.
    fn touching(&self, body: &BoundingBox) -> u32 {
        let count = |counts: &FxHashMap<(i32, i32), u32>, size| {
            Columns::under(body, size)
                .into_iter()
                .flat_map(Columns::iter)
                .filter_map(|column| counts.get(&column))
                .sum::<u32>()
        };
        count(&self.near, Self::COLUMN_SIZE) + count(&self.far, COLUMN_SIZE)
    }
}

/// Blocks a body can touch, stand on or land on.
fn contact_blocks(body: &BoundingBox) -> BoundingBox {
    let area = body.expand_towards(0.0, -1.0, 0.0);
    BoundingBox::new(
        area.min_block_pos().0.to_f64(),
        area.max_block_pos().0.to_f64() + Vector3::new(1.0, 1.0, 1.0),
    )
}

fn contact_may_change_blocks(
    world: &World,
    contact: &BoundingBox,
    sections: &mut FxHashMap<(i32, i32, i32), bool>,
) -> bool {
    if [
        contact.min.x,
        contact.min.y,
        contact.min.z,
        contact.max.x,
        contact.max.y,
        contact.max.z,
    ]
    .iter()
    .any(|value| !value.is_finite())
    {
        return true;
    }
    let bottom = world.dimension.min_y;
    let top = bottom + world.dimension.height;
    let min_y = (contact.min.y as i32).max(bottom);
    let max_y = ((contact.max.y - 1.0) as i32).min(top - 1);
    if min_y > max_y {
        return false;
    }
    let min = [
        get_section_cord(contact.min.x as i32),
        get_section_cord(min_y),
        get_section_cord(contact.min.z as i32),
    ];
    let max = [
        get_section_cord((contact.max.x - 1.0) as i32),
        get_section_cord(max_y),
        get_section_cord((contact.max.z - 1.0) as i32),
    ];
    let volume = (0..3).fold(1i64, |volume, axis| {
        volume.saturating_mul(i64::from(max[axis]) - i64::from(min[axis]) + 1)
    });
    if volume > MAX_CONTACT_SECTIONS {
        return true;
    }
    for x in min[0]..=max[0] {
        for z in min[2]..=max[2] {
            for y in min[1]..=max[1] {
                if *sections
                    .entry((x, y, z))
                    .or_insert_with(|| contact_section_may_change_blocks(world, x, y, z))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn contact_section_may_change_blocks(world: &World, x: i32, y: i32, z: i32) -> bool {
    world
        .level
        .read_chunk_sync(&Vector2::new(x, z), |chunk| {
            let blocks = chunk
                .section
                .block_sections
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let index = y - get_section_cord(chunk.section.min_y);
            usize::try_from(index)
                .ok()
                .and_then(|index| blocks.get(index))
                .is_none_or(|palette| {
                    palette.contains_matching(|state| {
                        let block = Block::from_state_id(state);
                        block.id == Block::END_GATEWAY.id || changes_on_contact(block)
                    })
                })
        })
        .unwrap_or(true)
}

fn grown_body(audited: &AuditedReach, extra: f64) -> BoundingBox {
    let (horizontal, vertical) = audited.motion;
    audited
        .bounding_box
        .expand(horizontal + extra, vertical + extra, horizontal + extra)
}

const fn union(a: &BoundingBox, b: &BoundingBox) -> BoundingBox {
    BoundingBox::new(
        Vector3::new(
            a.min.x.min(b.min.x),
            a.min.y.min(b.min.y),
            a.min.z.min(b.min.z),
        ),
        Vector3::new(
            a.max.x.max(b.max.x),
            a.max.y.max(b.max.y),
            a.max.z.max(b.max.z),
        ),
    )
}

#[cfg(debug_assertions)]
struct TickClaims {
    entity_id: i32,
    /// Empty if the tick runs alone.
    columns: Vec<Columns>,
    absent: Vec<i32>,
}

#[cfg(debug_assertions)]
thread_local! {
    /// Claims of the tick running on this thread as part of a plan.
    static TICKING: std::cell::RefCell<Option<Arc<TickClaims>>> =
        const { std::cell::RefCell::new(None) };
}

/// The entity ticking on this thread if its tick did not claim the column of this body.
#[cfg(debug_assertions)]
fn escaped_tick(entity_id: i32, body: &BoundingBox) -> Option<i32> {
    let (x, z) = center_column(body);
    let column = Columns {
        min: [x, z],
        max: [x, z],
    };
    TICKING.with_borrow(|ticking| {
        let claims = ticking.as_ref()?;
        let covered = claims.columns.is_empty()
            || claims.entity_id == entity_id
            || claims.absent.contains(&entity_id)
            || claims
                .columns
                .iter()
                .any(|columns| columns.contains(column));
        (!covered).then_some(claims.entity_id)
    })
}

/// Warns in debug builds when the ticking entity reaches one outside the columns it claimed.
#[cfg_attr(
    not(debug_assertions),
    expect(
        clippy::missing_const_for_fn,
        reason = "The debug implementation accesses thread-local state"
    )
)]
pub fn check_reached(entity: &Entity) {
    #[cfg(debug_assertions)]
    {
        use std::sync::atomic::{AtomicU32, Ordering};

        static REPORTED: AtomicU32 = AtomicU32::new(0);

        let body = entity.bounding_box.load();
        if let Some(ticking) = escaped_tick(entity.entity_id, &body)
            && REPORTED.fetch_add(1, Ordering::Relaxed) < 20
        {
            tracing::warn!(
                "Entity {ticking} reached {} {} at {:?} outside the columns its tick claimed; its tick reach is too small",
                entity.entity_type.resource_name,
                entity.entity_id,
                body.get_center(),
            );
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = entity;
}

/// Touching faces count as overlapping. Heights are ignored.
fn overlaps(a: &BoundingBox, b: &BoundingBox) -> bool {
    a.min.x <= b.max.x && a.max.x >= b.min.x && a.min.z <= b.max.z && a.max.z >= b.min.z
}

fn cells_of(min: f64, max: f64, size: f64) -> Option<std::ops::RangeInclusive<i32>> {
    if !min.is_finite() || !max.is_finite() || min > max {
        return None;
    }
    Some(column_of(min, size)..=column_of(max, size))
}

fn column_of(at: f64, size: f64) -> i32 {
    (at / size).floor() as i32
}

fn center_column(body: &BoundingBox) -> (i32, i32) {
    let center = body.get_center();
    (
        column_of(center.x, COLUMN_SIZE),
        column_of(center.z, COLUMN_SIZE),
    )
}

fn cell_count(range: &std::ops::RangeInclusive<i32>) -> Option<usize> {
    usize::try_from(i64::from(*range.end()) - i64::from(*range.start()) + 1).ok()
}

/// A rectangle of columns on the X and Z axes, including both ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Columns {
    min: [i32; 2],
    max: [i32; 2],
}

impl Columns {
    /// Columns of `size` blocks that `area` touches. `None` if it is not a finite box or needs
    /// more than [`MAX_TILES`].
    fn under(area: &BoundingBox, size: f64) -> Option<Self> {
        let x = cells_of(area.min.x, area.max.x, size)?;
        let z = cells_of(area.min.z, area.max.z, size)?;
        Self {
            min: [*x.start(), *z.start()],
            max: [*x.end(), *z.end()],
        }
        .within_limit()
    }

    /// The smallest rectangle around both. `None` if it needs more than [`MAX_TILES`].
    fn merge(self, other: Self) -> Option<Self> {
        Self {
            min: [0, 1].map(|axis| self.min[axis].min(other.min[axis])),
            max: [0, 1].map(|axis| self.max[axis].max(other.max[axis])),
        }
        .within_limit()
    }

    fn within_limit(self) -> Option<Self> {
        let tiles = |axis: usize| {
            let tile = |column: i32| i64::from(column.div_euclid(TILE_COLUMNS));
            tile(self.max[axis]) - tile(self.min[axis]) + 1
        };
        (tiles(0) * tiles(1) <= MAX_TILES).then_some(self)
    }

    fn contains(self, other: Self) -> bool {
        (0..2).all(|axis| self.min[axis] <= other.min[axis] && self.max[axis] >= other.max[axis])
    }

    fn iter(self) -> impl Iterator<Item = (i32, i32)> {
        (self.min[0]..=self.max[0])
            .flat_map(move |x| (self.min[1]..=self.max[1]).map(move |z| (x, z)))
    }

    fn tiles(self) -> impl Iterator<Item = (i32, i32)> {
        Self {
            min: self.min.map(|column| column.div_euclid(TILE_COLUMNS)),
            max: self.max.map(|column| column.div_euclid(TILE_COLUMNS)),
        }
        .iter()
    }

    /// The bits of a tile's columns that are part of the rectangle.
    fn mask(self, tile: (i32, i32)) -> u64 {
        const ROW: u64 = 0xFF;
        const FIRST_COLUMN: u64 = 0x0101_0101_0101_0101;
        let span = |axis: usize, tile: i32| {
            let origin = i64::from(tile) * i64::from(TILE_COLUMNS);
            let last = i64::from(TILE_COLUMNS) - 1;
            let from = (i64::from(self.min[axis]) - origin).max(0);
            let to = (i64::from(self.max[axis]) - origin).min(last);
            (from <= to).then_some((from, last - to))
        };
        let (Some((x, x_unused)), Some((z, z_unused))) = (span(0, tile.0), span(1, tile.1)) else {
            return 0;
        };
        let row = (ROW >> (x + x_unused)) << x;
        let rows = (FIRST_COLUMN >> (8 * (z + z_unused))) << (8 * z);
        row * rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{
        ai::test_support::world as test_world,
        experience_orb::ExperienceOrbEntity,
        mob::{enderman::EndermanEntity, zombie::zombie::ZombieEntity},
        projectile::arrow::ArrowEntity,
    };
    use sculith_nbt::compound::NbtCompound;
    use sculith_util::Difficulty;
    use sculith_world::chunk::ChunkData;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn plans_pause_when_they_do_not_pay_off() {
        const MS: Duration = Duration::from_millis(1);
        let mut schedule = Schedule::default();
        // How long entities tick without a plan before the next one.
        let pause = |schedule: &mut Schedule| {
            (0..10_000)
                .take_while(|_| {
                    let paused = !schedule.should_plan(MIN_PARALLEL_ENTITIES);
                    schedule.record_pause(MS);
                    paused
                })
                .count()
        };
        assert!(!schedule.should_plan(MIN_PARALLEL_ENTITIES - 1));
        for (run, expected) in [
            // Not worth running.
            (None, 1000),
            // Slower than one after another.
            (Some((14 * MS, 10 * MS)), 3000),
            // No gain without the time the threads cost each other.
            (Some((8 * MS, 14 * MS)), 1000),
        ] {
            for expected in [0, 0, expected, expected] {
                schedule.record_plan(2 * MS, run);
                assert_eq!(pause(&mut schedule), expected, "{run:?}");
            }
            schedule.record_plan(2 * MS, Some((8 * MS, 15 * MS)));
            assert_eq!(pause(&mut schedule), 0);
        }
    }

    /// Body in the middle of its row of chunks.
    fn cube(x: f64) -> BoundingBox {
        BoundingBox::new(Vector3::new(x, 64.0, 8.0), Vector3::new(x + 1.0, 65.0, 9.0))
    }

    /// Touches entities within `range` and changes no blocks.
    fn reader(x: f64, range: f64) -> TickReach {
        let body = cube(x);
        TickReach {
            body,
            entities: body.expand_all(range),
            block_reads: body,
            block_writes: None,
            global: false,
            links: Vec::new(),
        }
    }

    fn animal(x: f64) -> AuditedReach {
        AuditedReach {
            bounding_box: cube(x),
            motion: (0.25, 0.5),
            entities: 0.0,
            players: 0.0,
            block_reads: 0.0,
            route: None,
            changes_blocks: false,
            global: false,
            links: Vec::new(),
        }
    }

    const fn report(reach: EntityReach) -> Report {
        Report {
            #[cfg(debug_assertions)]
            entity_id: 0,
            reach,
            links: Vec::new(),
            rail: None,
            living: true,
            cost: 1,
        }
    }

    fn graph(
        world: &World,
        outliers: &Outliers,
        reports: impl IntoIterator<Item = Report>,
    ) -> TickGraph {
        let config = EntityIslandsConfig::default();
        let mut planner = Planner::new(world, outliers, &config);
        for report in reports {
            planner.add(report);
        }
        planner.finish().graph
    }

    /// Pairs of ticks that keep their order.
    fn ordered(world: &World, reaches: &[TickReach]) -> Vec<(usize, usize)> {
        let reports = reaches
            .iter()
            .map(|reach| report(EntityReach::Conservative(reach.clone())));
        let graph = graph(world, &Outliers::default(), reports);
        (0..reaches.len())
            .flat_map(|later| (0..later).map(move |earlier| (earlier, later)))
            .filter(|&(earlier, later)| graph.keeps_order(earlier, later))
            .collect()
    }

    fn unaudited(
        entity: &dyn EntityBase,
        outliers: &Outliers,
    ) -> Result<TickReach, Box<dyn std::error::Error>> {
        match EntityReach::of(entity, outliers, &EntityIslandsConfig::default()) {
            EntityReach::Conservative(reach) => Ok(reach),
            EntityReach::Audited(_) => Err("unexpected audited reach".into()),
        }
    }

    fn load_empty_chunk(world: &World, x: i32) -> Arc<ChunkData> {
        let chunk = ChunkData::empty_sync(x, 0);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(x, 0), chunk.clone());
        chunk
    }

    /// One tick of the fixture below, with the bodies it is linked to.
    struct Fixture {
        reach: TickReach,
        linked: Vec<BoundingBox>,
        absent: Vec<i32>,
    }

    impl Fixture {
        fn touches(&self, body: &BoundingBox) -> bool {
            overlaps(&self.reach.entities, body)
                || self
                    .linked
                    .iter()
                    .any(|linked| (linked.min, linked.max) == (body.min, body.max))
        }

        fn changes_blocks_of(&self, other: &Self) -> bool {
            self.reach.block_writes.is_some_and(|writes| {
                overlaps(&writes, &other.reach.block_reads)
                    || other
                        .reach
                        .block_writes
                        .is_some_and(|others| overlaps(&writes, &others))
            })
        }

        fn conflicts_with(&self, other: &Self, bystanders: &[BoundingBox]) -> bool {
            self.reach.global
                || other.reach.global
                || self.touches(&other.reach.body)
                || other.touches(&self.reach.body)
                || bystanders
                    .iter()
                    .any(|body| self.touches(body) && other.touches(body))
                || self.changes_blocks_of(other)
                || other.changes_blocks_of(self)
                || self.absent.iter().any(|id| other.absent.contains(id))
        }
    }

    #[tokio::test]
    async fn ticks_that_can_touch_the_same_things_keep_list_order() -> TestResult {
        use rand::{RngExt, SeedableRng, rngs::StdRng, seq::IndexedRandom};

        fn body(random: &mut StdRng, sizes: &[f64]) -> BoundingBox {
            let [x, z] = [(); 2].map(|()| random.random_range(-300.0..300.0));
            let size = sizes.choose(random).copied().unwrap_or_default();
            let min = Vector3::new(x, 0.0, z);
            BoundingBox::new(min, min.add_raw(size, 1.0, size))
        }

        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let mut random = StdRng::seed_from_u64(42);
        let (mut conflicts, mut free) = (0, 0);
        for _ in 0..24 {
            let bystanders: Vec<_> = (0..60)
                .map(|_| body(&mut random, &[0.25, 1.0, 8.0, 8.5, 50.0]))
                .collect();
            let mut outliers = Outliers::default();
            for body in &bystanders {
                outliers.add(*body, 0.0);
            }
            let ticks: Vec<_> = (0..120)
                .map(|index| {
                    let body = body(&mut random, &[0.25, 2.0, 8.0]);
                    let mut around = || {
                        let ranges: [f64; 4] = [0.0, 3.0, 20.0, 50.0];
                        body.expand_all(ranges.choose(&mut random).copied().unwrap_or_default())
                    };
                    let reach = TickReach {
                        body,
                        entities: around(),
                        block_reads: around(),
                        block_writes: (index % 3 == 0).then(around),
                        global: index % 50 == 49,
                        links: Vec::new(),
                    };
                    Fixture {
                        reach,
                        linked: (index % 10 == 1)
                            .then(|| bystanders.choose(&mut random).copied())
                            .flatten()
                            .into_iter()
                            .collect(),
                        absent: (index % 10 == 0)
                            .then(|| random.random_range(0..3))
                            .into_iter()
                            .collect(),
                    }
                })
                .collect();
            let graph = graph(
                &world,
                &outliers,
                ticks.iter().map(|tick| Report {
                    links: tick
                        .linked
                        .iter()
                        .map(|body| Ok(*body))
                        .chain(tick.absent.iter().map(|id| Err(*id)))
                        .collect(),
                    ..report(EntityReach::Conservative(tick.reach.clone()))
                }),
            );
            for later in 0..ticks.len() {
                for earlier in 0..later {
                    let conflict = ticks[earlier].conflicts_with(&ticks[later], &bystanders);
                    let keeps_order = graph.keeps_order(earlier, later);
                    assert!(
                        keeps_order || !conflict,
                        "{:?} and {:?} can overlap",
                        ticks[earlier].reach,
                        ticks[later].reach
                    );
                    conflicts += u32::from(conflict);
                    free += u32::from(!keeps_order);
                }
            }
        }
        world.level.shutdown().await;
        // The fixture is only useful with plenty of both.
        assert!(conflicts > 10_000 && free > 10_000, "{conflicts} {free}");
        Ok(())
    }

    #[tokio::test]
    async fn ticks_out_of_reach_do_not_wait() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let near = [0.0, 100.0, 1.5, 200.0].map(|x| reader(x, 0.5));
        assert_eq!(ordered(&world, &near), [(0, 2)]);
        // It is enough that one of them reaches the other.
        assert_eq!(
            ordered(&world, &[reader(0.0, 60.0), reader(55.0, 0.0)]),
            [(0, 1)]
        );
        // Two ticks can read the same blocks, but not while one changes them.
        let mut ticks = [reader(0.0, 0.0), reader(60.0, 0.0)];
        ticks[1].block_reads = ticks[1].body.expand_all(50.0);
        assert!(ordered(&world, &ticks).is_empty());
        ticks[0].block_writes = Some(ticks[0].body.expand_all(BLOCK_UPDATE_REACH));
        assert_eq!(ordered(&world, &ticks), [(0, 1)]);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn global_and_unbounded_ticks_run_alone() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let mut ticks = [0.0, 300.0, 600.0, 900.0].map(|x| reader(x, 0.0));
        assert!(ordered(&world, &ticks).is_empty());
        let around_the_second = [(0, 1), (0, 2), (1, 2), (0, 3), (1, 3)];
        ticks[1].global = true;
        assert_eq!(ordered(&world, &ticks), around_the_second);
        for range in [2000.0, 1.0e20, f64::INFINITY, f64::NAN] {
            let unbounded = ticks[1].body.expand_all(range);
            for tick in [
                TickReach {
                    entities: unbounded,
                    ..reader(300.0, 0.0)
                },
                TickReach {
                    block_reads: unbounded,
                    ..reader(300.0, 0.0)
                },
                TickReach {
                    block_writes: Some(unbounded),
                    ..reader(300.0, 0.0)
                },
            ] {
                ticks[1] = tick;
                assert_eq!(ordered(&world, &ticks), around_the_second, "{range}");
            }
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn writers_wait_for_more_readers_than_a_tile_keeps() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let shared = cube(0.0);
        let writer = TickReach {
            block_writes: Some(shared),
            ..reader(0.0, 0.0)
        };
        let readers = (0..2 * MAX_SHARED_CLAIMS).map(|index| TickReach {
            block_reads: shared,
            ..reader(500.0 + 40.0 * index as f64, 0.0)
        });
        let ticks: Vec<_> = std::iter::once(writer.clone())
            .chain(readers)
            .chain([writer])
            .collect();
        let last = ticks.len() - 1;
        let ordered = ordered(&world, &ticks);
        for index in 1..last {
            assert!(ordered.contains(&(0, index)));
            assert!(ordered.contains(&(index, last)));
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn detonating_tnt_runs_alone() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let tnt = TNTEntity::new(
            Entity::new(
                world.clone(),
                Vector3::new(0.0, 64.0, 0.0),
                &EntityType::TNT,
            ),
            TNTEntity::DEFAULT_POWER,
            TNTEntity::DEFAULT_FUSE,
        );
        for (fuse, alone) in [(2, false), (1, true), (0, true)] {
            let mut nbt = NbtCompound::new();
            nbt.put_short("fuse", fuse);
            nbt.put_float("explosion_power", 128.0);
            tnt.read_custom_nbt(&nbt);
            let reach = unaudited(&tnt, &Outliers::default())?;
            let ordered = ordered(&world, &[reader(150.0, 0.0), reach, reader(400.0, 0.0)]);
            if alone {
                assert_eq!(ordered, [(0, 1), (0, 2), (1, 2)]);
            } else {
                assert!(ordered.is_empty());
            }
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn carts_that_can_act_anywhere_run_alone() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        for (entity_type, power, alone) in [
            (&EntityType::MINECART, 4.0, false),
            (&EntityType::COMMAND_BLOCK_MINECART, 4.0, true),
            (&EntityType::TNT_MINECART, 4.0, false),
            (&EntityType::TNT_MINECART, 128.0, true),
        ] {
            let cart = MinecartEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.0, 64.0, 8.0),
                entity_type,
            ));
            let mut nbt = NbtCompound::new();
            nbt.put_float("explosion_power", power);
            cart.read_custom_nbt(&nbt);
            let reach = unaudited(&cart, &Outliers::default())?;
            let ordered = ordered(&world, &[reach, reader(400.0, 0.0)]);
            assert_eq!(!ordered.is_empty(), alone, "{}", entity_type.resource_name);
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn orbs_keep_order_with_ticks_around_a_player_they_can_follow() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        load_empty_chunk(&world, 0);
        let position = Vector3::new(8.0, 64.0, 8.0);
        let orb = ExperienceOrbEntity::new(
            Entity::new(world.clone(), position, &EntityType::EXPERIENCE_ORB),
            1,
        );
        let (outliers, config) = (Outliers::default(), EntityIslandsConfig::default());
        // The player can stand at the start of the next column.
        for (x, waits) in [(20.5, true), (36.5, false)] {
            let ticks = [
                Report::of(&world, &orb, &outliers, &config),
                report(EntityReach::Conservative(reader(x, 0.0))),
            ];
            assert_eq!(graph(&world, &outliers, ticks).keeps_order(0, 1), waits);
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn unaudited_motion_claims_the_destination() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let zombie = ZombieEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 8.0),
            &EntityType::ZOMBIE,
        ));
        for speed in [0.0, 96.0, -96.0] {
            let velocity = Vector3::new(speed, 0.0, 0.0);
            zombie.get_entity().velocity.store(velocity);
            let reach = unaudited(zombie.as_ref(), &Outliers::default())?;
            let ordered = ordered(&world, &[reach, reader(160.0, 0.0), reader(-160.0, 0.0)]);
            if speed == 0.0 {
                assert!(ordered.is_empty());
            } else {
                assert_eq!(ordered, [(0, 1), (0, 2)]);
            }
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_huge_follow_range_runs_alone_and_is_not_changed() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let zombie = ZombieEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 8.0),
            &EntityType::ZOMBIE,
        ));
        let living = &zombie.get_mob_entity().living_entity;
        living.set_attribute_base(&Attributes::FOLLOW_RANGE, 1000.0);
        let reach = unaudited(zombie.as_ref(), &Outliers::default())?;
        assert_eq!(ordered(&world, &[reach, reader(20_000.0, 0.0)]), [(0, 1)]);
        assert_eq!(
            living.get_attribute_value(&Attributes::FOLLOW_RANGE),
            1000.0
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_hit_claims_the_room_its_victim_reacts_in() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let at = |x: f64, entity_type| {
            Entity::new(world.clone(), Vector3::new(x, 64.0, 8.0), entity_type)
        };
        let zombie = ZombieEntity::new(at(10.0, &EntityType::ZOMBIE));
        zombie
            .get_mob_entity()
            .living_entity
            .set_attribute_base(&Attributes::SPAWN_REINFORCEMENTS, 0.1);
        let zombie: Arc<dyn EntityBase> = zombie;
        let enderman = EndermanEntity::new(at(-10.0, &EntityType::ENDERMAN));
        let far_enderman = EndermanEntity::new(at(-60.0, &EntityType::ENDERMAN));
        let arrow = ArrowEntity::new(at(0.0, &EntityType::ARROW), None);
        let hits = EntityIslandsConfig::default().unaudited_reach;
        let expect_reaction = |victims: &[Arc<dyn EntityBase>], reaction: f64| -> TestResult {
            let reach = unaudited(&arrow, &Outliers::among(victims, &[]))?;
            let body = arrow.get_entity().bounding_box.load();
            assert_eq!(body.min.x - reach.entities.min.x, hits + reaction);
            Ok(())
        };
        let set_difficulty = |difficulty| {
            let mut info = world.level_info.load().as_ref().clone();
            info.difficulty = difficulty;
            world.level_info.store(Arc::new(info));
        };
        set_difficulty(Difficulty::Normal);
        expect_reaction(&[], REACTION_REACH)?;
        expect_reaction(std::slice::from_ref(&zombie), REACTION_REACH)?;
        expect_reaction(&[far_enderman], REACTION_REACH)?;
        expect_reaction(&[zombie.clone(), enderman.clone()], 32.0)?;
        // Reinforcements appear up to 40 blocks away.
        set_difficulty(Difficulty::Hard);
        expect_reaction(&[enderman, zombie], 41.0)?;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn oversized_contact_scans_run_alone() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        for motion in [8.0, f64::INFINITY, f64::NAN] {
            let mut fast = animal(0.0);
            fast.motion = (motion, motion);
            fast.scan_contact_blocks(&world);
            let ticks = [fast, animal(1000.0)].map(|reach| report(EntityReach::Audited(reach)));
            assert!(graph(&world, &Outliers::default(), ticks).keeps_order(0, 1));
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn only_earlier_animals_push_this_tick() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let (outliers, config) = (Outliers::default(), EntityIslandsConfig::default());
        let mut planner = Planner::new(&world, &outliers, &config);
        for (x, pushes) in [(1.0, 0), (1.0, 1), (1.0, 2), (40.0, 0)] {
            let extra = PUSH_SPEED * f64::from(pushes);
            let expected = cube(x).expand(0.25 + extra, 0.5 + extra, 0.25 + extra);
            let body = planner.bound(&animal(x), true).body;
            assert_eq!((body.min, body.max), (expected.min, expected.max));
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn earlier_unaudited_neighbours_can_throw_animals() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let (outliers, config) = (Outliers::default(), EntityIslandsConfig::default());
        let mut planner = Planner::new(&world, &outliers, &config);
        let expect = |planner: &mut Planner<'_>, x: f64, extra: f64, changes_blocks: bool| {
            let expected = cube(x).expand(0.25 + extra, 0.5 + extra, 0.25 + extra);
            let reach = planner.bound(&animal(x), true);
            assert_eq!(
                (reach.body.min, reach.body.max),
                (expected.min, expected.max)
            );
            assert_eq!(reach.block_writes.is_some(), changes_blocks);
        };
        expect(&mut planner, 30.0, 0.0, false);
        let zombie = TickReach::conservative(&cube(40.0), 10.0, Vec::new());
        planner.add(report(EntityReach::Conservative(zombie)));
        // Pushed by the zombie and the first animal, and hit by the zombie.
        let thrown = config.knockback_reach + PUSH_SPEED * 2.0;
        expect(&mut planner, 30.0, thrown, true);
        expect(&mut planner, 400.0, 0.0, false);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn thrown_animals_change_blocks_only_where_contact_can() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let (outliers, config) = (Outliers::default(), EntityIslandsConfig::default());
        let changes_blocks = || {
            let mut planner = Planner::new(&world, &outliers, &config);
            planner.add(report(EntityReach::Conservative(reader(12.0, 0.0))));
            planner.bound(&animal(12.0), true).block_writes.is_some()
        };
        // It can land in the next chunk.
        load_empty_chunk(&world, 0);
        assert!(changes_blocks());
        let neighbor = load_empty_chunk(&world, 1);
        assert!(!changes_blocks());
        neighbor.set_block_absolute_y(0, 63, 8, Block::STONE_PRESSURE_PLATE.default_state.id);
        assert!(changes_blocks());
        neighbor.set_block_absolute_y(0, 63, 8, Block::AIR.default_state.id);
        assert!(!changes_blocks());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn chest_carts_change_blocks_only_where_a_rail_can_activate() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let chunk = load_empty_chunk(&world, 0);
        let pos = Vector3::new(8.5, 40.0, 8.5);
        let entity = Entity::new(world.clone(), pos, &EntityType::CHEST_MINECART);
        let cart =
            MinecartEntity::new(Entity::new(world.clone(), pos, &EntityType::CHEST_MINECART));
        let (outliers, config) = (Outliers::default(), EntityIslandsConfig::default());
        let report_of = |entity: &dyn EntityBase| Report::of(&world, entity, &outliers, &config);
        // Whether a tick that only reads blocks near the cart has to wait for it.
        let reader_waits = |before: Option<Report>, cart: Report| {
            let mut distant = reader(60.0, 0.0);
            distant.block_reads = distant.body.expand_all(20.0);
            let distant = report(EntityReach::Conservative(distant));
            let index = usize::from(before.is_some());
            let reports = before.into_iter().chain([cart, distant]);
            graph(&world, &outliers, reports).keeps_order(index, index + 1)
        };
        assert!(!reader_waits(None, report_of(&cart)));
        // Another kind of entity with the same type keeps the usual reach.
        assert!(reader_waits(None, report_of(&entity)));

        chunk.set_block_absolute_y(8, 39, 8, Block::DETECTOR_RAIL.default_state.id);
        assert!(reader_waits(None, report_of(&cart)));
        chunk.set_block_absolute_y(8, 39, 8, Block::AIR.default_state.id);

        // An earlier tick can place the rail first.
        let writer = TickReach {
            block_writes: Some(cube(8.0)),
            ..reader(8.0, 0.0)
        };
        let writer = report(EntityReach::Conservative(writer));
        assert!(reader_waits(Some(writer), report_of(&cart)));

        world.level.loaded_chunks.remove(&Vector2::new(0, 0));
        assert!(reader_waits(None, report_of(&cart)));
        world.level.shutdown().await;
        Ok(())
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn plans_notice_ticks_that_leave_their_columns() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_world(&folder);
        let (outliers, config) = (Outliers::default(), EntityIslandsConfig::default());
        let mut planner = Planner::new(&world, &outliers, &config);
        for id in [7, 8] {
            planner.add(Report {
                entity_id: id,
                links: vec![Err(9)],
                ..report(EntityReach::Conservative(TickReach {
                    global: id == 8,
                    ..reader(0.0, 1.0)
                }))
            });
        }
        let (near, far) = (cube(3.0), cube(300.0));
        assert_eq!(escaped_tick(1, &far), None);
        planner.finish().run(|index| {
            assert_eq!(escaped_tick(1, &near), None);
            assert_eq!(escaped_tick(1, &far), (index == 0).then_some(7));
            // Itself, and an entity it is linked to that was not in the world.
            assert_eq!(escaped_tick(7, &far), None);
            assert_eq!(escaped_tick(9, &far), None);
        });
        assert_eq!(escaped_tick(1, &far), None);
        world.level.shutdown().await;
        Ok(())
    }
}
