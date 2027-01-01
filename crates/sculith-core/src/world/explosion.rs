mod drops;
use std::sync::Arc;

use crate::entity::boss::ender_dragon::EnderDragonEntity;
use crate::entity::projectile::fireball::FireballEntity;
use rustc_hash::{FxHashMap, FxHashSet};
use sculith_data::{
    Block, BlockState, BlockStateId,
    attributes::Attributes,
    damage::DamageType,
    entity::EntityType,
    fluid::Fluid,
    particle::Particle,
    sound::Sound,
    tag::{Tag, Taggable},
};
use sculith_protocol::{
    VarInt,
    bedrock::client::{level_event::CLevelEvent, level_sound_event::CLevelSoundEvent},
};
use sculith_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};
use sculith_world::chunk::ChunkData;

use crate::{
    block::ExplodeArgs,
    entity::{Entity, EntityBase, projectile::is_redirectable, tnt::TNTEntity},
    world::loot::LootContextParameters,
};

use super::{BlockFlags, World};

/// Defines the type of explosion interaction with the world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplosionInteraction {
    None,
    Block,
    Mob,
    Tnt,
    Trigger,
}

/// Defines how an explosion interacts with blocks in the world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockInteraction {
    /// Keeps blocks intact (no block damage, no drops).
    Keep,
    /// Destroys blocks and drops 100% of items without decay.
    Destroy,
    /// Destroys blocks and applies loot decay based on explosion radius.
    DestroyWithDecay,
    /// Triggers block effects without destroying them.
    TriggerBlock,
}

/// Defines how damage and block destruction are calculated for an explosion.
pub trait ExplosionDamageCalculator: Send + Sync {
    /// Returns the block's explosion resistance. If None, the block is treated as air/empty.
    fn get_block_explosion_resistance(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        block: &Block,
        fluid: &sculith_data::fluid::FluidState,
    ) -> Option<f32> {
        if block.default_state.is_air() && fluid.is_empty {
            None
        } else {
            Some(fluid.blast_resistance.max(block.blast_resistance))
        }
    }

    /// Returns whether this block should be destroyed / affected by the explosion.
    fn should_block_explode(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        _block: &Block,
        _power: f32,
    ) -> bool {
        true
    }

    /// Returns whether the entity should take damage from the explosion.
    fn should_damage_entity(&self, _explosion: &Explosion, _entity: &dyn EntityBase) -> bool {
        true
    }

    /// Returns knockback multiplier for the given entity (default 1.0).
    fn get_knockback_multiplier(&self, _entity: &dyn EntityBase) -> f32 {
        1.0
    }

    /// Calculates the damage amount to deal to the entity given the exposure.
    fn get_entity_damage_amount(
        &self,
        explosion: &Explosion,
        entity: &dyn EntityBase,
        exposure: f32,
    ) -> f32 {
        let radius = explosion.power as f64 * 2.0;
        let distance = (entity
            .get_entity()
            .pos
            .load()
            .squared_distance_to_vec(&explosion.pos))
        .sqrt()
            / radius;
        let damage_multiplier = (1.0 - distance) * exposure as f64;
        (f64::midpoint(damage_multiplier * damage_multiplier, damage_multiplier) * 7.0 * radius
            + 1.0) as f32
    }
}

/// Default explosion damage calculator implementing vanilla standard explosion rules.
pub struct DefaultExplosionDamageCalculator;

impl ExplosionDamageCalculator for DefaultExplosionDamageCalculator {}

/// A configurable explosion damage calculator (e.g. for wind charges, mace wind bursts).
pub struct SimpleExplosionDamageCalculator {
    pub explodes_blocks: bool,
    pub damages_entities: bool,
    pub knockback_multiplier: Option<f32>,
    pub immune_blocks: Option<&'static Tag>,
}

impl SimpleExplosionDamageCalculator {
    #[must_use]
    pub const fn new(
        explodes_blocks: bool,
        damages_entities: bool,
        knockback_multiplier: Option<f32>,
        immune_blocks: Option<&'static Tag>,
    ) -> Self {
        Self {
            explodes_blocks,
            damages_entities,
            knockback_multiplier,
            immune_blocks,
        }
    }
}

impl ExplosionDamageCalculator for SimpleExplosionDamageCalculator {
    fn get_block_explosion_resistance(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        block: &Block,
        fluid: &sculith_data::fluid::FluidState,
    ) -> Option<f32> {
        if let Some(immune_tag) = self.immune_blocks {
            return block.has_tag(immune_tag).then_some(3_600_000.0);
        }
        if block.default_state.is_air() && fluid.is_empty {
            None
        } else {
            Some(fluid.blast_resistance.max(block.blast_resistance))
        }
    }

    fn should_block_explode(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        _block: &Block,
        _power: f32,
    ) -> bool {
        self.explodes_blocks
    }

    fn should_damage_entity(&self, _explosion: &Explosion, _entity: &dyn EntityBase) -> bool {
        self.damages_entities
    }

    fn get_knockback_multiplier(&self, _entity: &dyn EntityBase) -> f32 {
        self.knockback_multiplier.unwrap_or(1.0)
    }
}

pub struct Explosion<'a> {
    power: f32,
    pos: Vector3<f64>,
    block_interaction: BlockInteraction,
    damage_calculator: Option<Arc<dyn ExplosionDamageCalculator>>,
    preserve_rails: bool,
    source: Option<&'a dyn EntityBase>,
    /// The entity credited with the explosion when it isn't the source itself.
    indirect_source: Option<Arc<dyn EntityBase>>,
    source_is_indirect: bool,
    damage_type: Option<DamageType>,
    small_particle: Particle,
    large_particle: Particle,
    sound: Sound,
    from_wind_charge: bool,
}

impl<'a> Explosion<'a> {
    #[must_use]
    pub const fn new(power: f32, pos: Vector3<f64>, block_interaction: BlockInteraction) -> Self {
        Self {
            power,
            pos,
            block_interaction,
            damage_calculator: None,
            preserve_rails: false,
            source: None,
            indirect_source: None,
            source_is_indirect: false,
            damage_type: None,
            small_particle: Particle::Explosion,
            large_particle: Particle::ExplosionEmitter,
            sound: Sound::EntityGenericExplode,
            from_wind_charge: false,
        }
    }

    #[must_use]
    pub fn with_damage_calculator(
        mut self,
        calculator: Arc<dyn ExplosionDamageCalculator>,
    ) -> Self {
        self.damage_calculator = Some(calculator);
        self
    }

    #[must_use]
    pub const fn preserving_rails(mut self) -> Self {
        self.preserve_rails = true;
        self
    }

    /// Sets the entity that exploded and who gets the credit for it:
    /// primed TNT credits whoever lit it, a living entity itself and a projectile its living owner.
    #[must_use]
    pub fn with_source(mut self, source: &'a dyn EntityBase) -> Self {
        self.source = Some(source);
        self.source_is_indirect = source.get_living_entity().is_some();
        self.indirect_source = if self.source_is_indirect {
            None
        } else {
            let world = source.get_entity().world.load();
            let owner = source.cast_any().downcast_ref::<TNTEntity>().map_or_else(
                || {
                    source
                        .get_projectile_owner()
                        .and_then(|owner| owner.get(&world))
                },
                |tnt| tnt.owner.get(&world),
            );
            owner.filter(|owner| owner.get_living_entity().is_some())
        };
        self
    }

    /// Credits the explosion to `cause` instead of the source's owner, for sources that pass their own damage source.
    #[must_use]
    pub fn with_indirect_source(mut self, cause: Option<Arc<dyn EntityBase>>) -> Self {
        self.source_is_indirect = false;
        self.indirect_source = cause;
        self
    }

    #[must_use]
    pub const fn with_damage_type(mut self, damage_type: DamageType) -> Self {
        self.damage_type = Some(damage_type);
        self
    }

    #[must_use]
    pub const fn center(&self) -> Vector3<f64> {
        self.pos
    }

    #[must_use]
    pub const fn power(&self) -> f32 {
        self.power
    }

    #[must_use]
    pub const fn source(&self) -> Option<&'a dyn EntityBase> {
        self.source
    }

    #[must_use]
    pub fn indirect_source(&self) -> Option<&dyn EntityBase> {
        if self.source_is_indirect {
            self.source
        } else {
            self.indirect_source.as_deref()
        }
    }

    /// Credited explosions with a source deal `player_explosion` damage, which changes the death message.
    #[must_use]
    pub fn damage_type(&self) -> DamageType {
        self.damage_type.unwrap_or(
            if self.source.is_some() && self.indirect_source().is_some() {
                DamageType::PLAYER_EXPLOSION
            } else {
                DamageType::EXPLOSION
            },
        )
    }

    #[must_use]
    pub const fn with_particles_and_sound(
        mut self,
        small_particle: Particle,
        large_particle: Particle,
        sound: Sound,
    ) -> Self {
        self.small_particle = small_particle;
        self.large_particle = large_particle;
        self.sound = sound;
        self
    }

    #[must_use]
    pub const fn from_wind_charge(mut self) -> Self {
        self.from_wind_charge = true;
        self
    }

    /// Mirrors `ServerExplosion.isSmall`.
    #[must_use]
    pub const fn is_small(&self) -> bool {
        self.power < 2.0 || matches!(self.block_interaction, BlockInteraction::Keep)
    }

    #[must_use]
    pub const fn particle(&self) -> Particle {
        if self.is_small() {
            self.small_particle
        } else {
            self.large_particle
        }
    }

    #[must_use]
    pub const fn sound(&self) -> Sound {
        self.sound
    }

    // Dragonfly uses a positional LevelEvent and a separate LevelSoundEvent.
    // These event IDs and sound keys are shared by Bedrock 2225 and 2259.
    pub(super) fn bedrock_effects(&self) -> Option<(CLevelEvent, CLevelSoundEvent)> {
        let (event, sound) = match (self.particle(), self.sound) {
            (Particle::Explosion | Particle::ExplosionEmitter, Sound::EntityGenericExplode) => {
                (2025, "explode")
            }
            (
                Particle::GustEmitterSmall | Particle::GustEmitterLarge,
                Sound::EntityWindChargeWindBurst,
            ) => (3614, "wind_charge.burst"),
            (
                Particle::GustEmitterSmall | Particle::GustEmitterLarge,
                Sound::EntityBreezeWindBurst,
            ) => (3610, "breeze_wind_charge.burst"),
            _ => return None,
        };
        let position = self.pos.to_f32_lossy();
        Some((
            CLevelEvent {
                event_id: VarInt(event),
                position,
                data: VarInt(0),
            },
            CLevelSoundEvent {
                sound_event: sound.into(),
                position,
                data: VarInt(-1),
                actor_identifier: ":".into(),
                is_baby: false,
                is_global: false,
                actor_unique_id: 0,
                fire_at_position: None,
            },
        ))
    }

    fn protects_rail(&self, world: &World, pos: &BlockPos, block: &Block) -> bool {
        self.preserve_rails && (Self::is_rail(block) || Self::is_rail(world.get_block(&pos.up())))
    }

    fn is_rail(block: &Block) -> bool {
        block.id == Block::RAIL.id
            || block.id == Block::POWERED_RAIL.id
            || block.id == Block::DETECTOR_RAIL.id
            || block.id == Block::ACTIVATOR_RAIL.id
    }

    #[allow(clippy::too_many_lines)]
    fn get_blocks_to_destroy(
        &self,
        world: &World,
        mut reached_air: Option<&mut FxHashSet<BlockPos>>,
    ) -> FxHashMap<BlockPos, (&'static Block, &'static BlockState)> {
        let mut map = FxHashMap::default();

        let mut chunk_cache: FxHashMap<
            sculith_util::math::vector2::Vector2<i32>,
            Option<Arc<ChunkData>>,
        > = FxHashMap::default();

        let default_calc = DefaultExplosionDamageCalculator;
        let calc: &dyn ExplosionDamageCalculator = match &self.damage_calculator {
            Some(c) => c.as_ref(),
            None => &default_calc,
        };

        for x in 0..16 {
            for y in 0..16 {
                for z in 0..16 {
                    if x > 0 && x < 15 && y > 0 && y < 15 && z > 0 && z < 15 {
                        continue;
                    }

                    let mut dir_x = f64::from(x) / 7.5 - 1.0;
                    let mut dir_y = f64::from(y) / 7.5 - 1.0;
                    let mut dir_z = f64::from(z) / 7.5 - 1.0;

                    let length = (dir_x * dir_x + dir_y * dir_y + dir_z * dir_z).sqrt();
                    dir_x /= length;
                    dir_y /= length;
                    dir_z /= length;

                    let mut pos_x = self.pos.x;
                    let mut pos_y = self.pos.y;
                    let mut pos_z = self.pos.z;

                    let random_val = rand::random::<f32>();
                    let mut h = self.power * random_val.mul_add(0.6, 0.7);

                    while h > 0.0 {
                        let block_pos = BlockPos::floored(pos_x, pos_y, pos_z);

                        if !world.is_in_build_limit(block_pos) {
                            break;
                        }

                        let (chunk_pos, relative) = block_pos.chunk_and_chunk_relative_position();

                        let chunk_opt = chunk_cache.entry(chunk_pos).or_insert_with(|| {
                            world
                                .level
                                .read_chunk_sync(&chunk_pos, std::clone::Clone::clone)
                        });

                        let state_id = if let Some(chunk) = chunk_opt {
                            chunk
                                .section
                                .get_block_absolute_y(
                                    relative.x as usize,
                                    block_pos.0.y,
                                    relative.z as usize,
                                )
                                .unwrap_or(Block::AIR.default_state.id)
                        } else {
                            Block::AIR.default_state.id
                        };

                        let (block, state) = BlockState::from_id_with_block(state_id);

                        let (_fluid, fluid_state) = Fluid::from_state_id(state_id).map_or_else(
                            || {
                                if block.is_waterlogged(state_id) {
                                    (&Fluid::FLOWING_WATER, &Fluid::FLOWING_WATER.states[0])
                                } else {
                                    (&Fluid::EMPTY, &Fluid::EMPTY.states[0])
                                }
                            },
                            |raw_fluid| {
                                let f = raw_fluid.to_flowing();
                                (f, &f.states[0])
                            },
                        );

                        if !state.is_air() || !fluid_state.is_empty {
                            let protects_rail = self.protects_rail(world, &block_pos, block);
                            let resistance = if protects_rail {
                                Some(0.0)
                            } else {
                                calc.get_block_explosion_resistance(
                                    self,
                                    world,
                                    &block_pos,
                                    block,
                                    fluid_state,
                                )
                            };

                            // The exploding entity adjusts resistance
                            // unless the explosion brought its own calculator.
                            let resistance = match (self.source, &self.damage_calculator) {
                                (Some(source), None) => resistance
                                    .map(|r| source.get_block_explosion_resistance(block, r)),
                                _ => resistance,
                            };
                            if let Some(resistance) = resistance {
                                h -= (resistance + 0.3) * 0.3;
                            }

                            if h > 0.0
                                && !protects_rail
                                && calc.should_block_explode(self, world, &block_pos, block, h)
                            {
                                map.insert(block_pos, (block, state));
                            }
                        } else if let Some(air) = reached_air.as_deref_mut()
                            && chunk_opt.is_some()
                        {
                            // Air reached by a large fireball can ignite after destruction.
                            // It must never run block callbacks or count as destroyed.
                            air.insert(block_pos);
                        }

                        pos_x += dir_x * 0.3;
                        pos_y += dir_y * 0.3;
                        pos_z += dir_z * 0.3;
                        h -= 0.225_000_01;
                    }
                }
            }
        }
        map
    }

    fn hurt_target(
        &self,
        target: &dyn EntityBase,
        calc: &dyn ExplosionDamageCalculator,
        exposure: f32,
    ) {
        let amount = calc.get_entity_damage_amount(self, target, exposure);
        target.damage_with_context(
            target,
            amount,
            self.damage_type(),
            None,
            self.source,
            self.indirect_source(),
        );
    }

    fn hurt_dragon_parts(
        &self,
        dragon: &EnderDragonEntity,
        world: &Arc<World>,
        area: &BoundingBox,
        calc: &dyn ExplosionDamageCalculator,
    ) {
        if !dragon.is_live_in(world)
            || !calc.should_damage_entity(self, dragon)
            || self
                .source
                .is_some_and(|s| !s.do_teams_allow_damage(dragon))
        {
            return;
        }
        let radius = f64::from(self.power) * 2.0;
        // Use the normal part damage path in Java registration order. All
        // hits share one living cooldown, so adjacent hit boxes cannot stack.
        for part in &dragon.parts {
            let actor = &part.entity;
            if actor.is_removed()
                || !area.intersects(&actor.bounding_box.load())
                || actor.pos.load().squared_distance_to_vec(&self.pos) > radius * radius
            {
                continue;
            }
            let exposure = Self::calculate_exposure(&self.pos, actor, world);
            self.hurt_target(part.as_ref(), calc, exposure);
        }
    }

    fn damage_entities(&self, world: &Arc<World>) {
        // Explosion is too small
        if self.power < 1.0e-5 {
            return;
        }

        let radius = self.power as f64 * 2.0;
        let min_x = (self.pos.x - radius - 1.0).floor() as i32;
        let max_x = (self.pos.x + radius + 1.0).floor() as i32;
        let min_y = (self.pos.y - radius - 1.0).floor() as i32;
        let max_y = (self.pos.y + radius + 1.0).floor() as i32;
        let min_z = (self.pos.z - radius - 1.0).floor() as i32;
        let max_z = (self.pos.z + radius + 1.0).floor() as i32;

        let search_box = BoundingBox::new(
            Vector3::new(min_x as f64, min_y as f64, min_z as f64),
            Vector3::new(max_x as f64, max_y as f64, max_z as f64),
        );

        // A wing or tail may reach into the blast without the parent box.
        let entities = world.projectile_targets_at_box(&search_box, false);

        let default_calc = DefaultExplosionDamageCalculator;
        let calc: &dyn ExplosionDamageCalculator = match &self.damage_calculator {
            Some(c) => c.as_ref(),
            None => &default_calc,
        };

        for entity_base in entities {
            if entity_base.is_immune_to_explosion() {
                continue;
            }

            // Skip spectators (no damage, no knockback)
            if entity_base.is_spectator() {
                continue;
            }

            let entity = entity_base.get_entity();
            if self
                .source
                .is_some_and(|source| source.get_entity().entity_id == entity.entity_id)
            {
                continue;
            }

            let dragon = entity_base.cast_any().downcast_ref::<EnderDragonEntity>();
            if let Some(dragon) = dragon {
                self.hurt_dragon_parts(dragon, world, &search_box, calc);
            }

            let distance = (entity.pos.load().squared_distance_to_vec(&self.pos)).sqrt() / radius;
            if distance > 1.0 {
                continue;
            }

            // The enclosing dragon box contributes knockback once, never a second hit.
            let should_damage =
                dragon.is_none() && calc.should_damage_entity(self, entity_base.as_ref());
            let knockback_multiplier = calc.get_knockback_multiplier(entity_base.as_ref()) as f64;

            let exposure = if !should_damage && knockback_multiplier == 0.0 {
                0.0
            } else {
                Self::calculate_exposure(&self.pos, entity, world) as f64
            };

            if should_damage
                && self
                    .source
                    .is_none_or(|source| source.do_teams_allow_damage(entity_base.as_ref()))
            {
                self.hurt_target(entity_base.as_ref(), calc, exposure as f32);
            }

            // Even full cover receives the damage calculator's minimum damage.
            if exposure == 0.0 {
                continue;
            }

            // Calculate and apply knockback
            let dir_pos = if entity.entity_type == &EntityType::TNT {
                entity.pos.load()
            } else {
                entity.get_eye_pos()
            };
            let direction = (dir_pos - self.pos).normalize();

            let knockback_resistance = entity_base.get_living_entity().map_or(0.0, |living| {
                living.get_attribute_value(&Attributes::EXPLOSION_KNOCKBACK_RESISTANCE)
            });
            let knockback_power =
                (1.0 - distance) * exposure * knockback_multiplier * (1.0 - knockback_resistance);
            let knockback = direction * knockback_power;
            // Vanilla `ServerExplosion.hurtEntities`: creative flyers get no knockback.
            if !entity_base
                .get_player()
                .is_some_and(|player| player.is_creative() && player.is_flying())
            {
                // A living entity's goes through `EntityKnockbackEvent`
                let knockback = if entity_base.get_living_entity().is_some() {
                    entity.fire_knockback_events(knockback_power, knockback, None)
                } else {
                    Some(knockback)
                };
                if let Some(knockback) = knockback {
                    entity.add_velocity(knockback);
                }
            }

            self.on_explosion_hit(entity_base.as_ref());
        }
    }

    /// A pushed redirectable projectile now belongs to whoever caused the explosion, and a player remembers the
    /// impulse for fall damage.
    fn on_explosion_hit(&self, entity_base: &dyn EntityBase) {
        if is_redirectable(entity_base.get_entity())
            && let Some(owner) = entity_base.get_projectile_owner()
        {
            owner.set_uuid(
                self.indirect_source()
                    .map(|cause| cause.get_entity().entity_uuid),
            );
        } else if let Some(player) = entity_base.get_player() {
            player
                .living_entity
                .set_ignore_fall_damage_from_current_impulse(
                    self.from_wind_charge,
                    player.position(),
                );
        }
    }

    fn calculate_exposure(
        explosion_pos: &Vector3<f64>,
        entity: &Entity,
        world: &Arc<World>,
    ) -> f32 {
        let bbox = entity.bounding_box.load();

        let step_x = 1.0 / ((bbox.max.x - bbox.min.x) * 2.0 + 1.0);
        let step_y = 1.0 / ((bbox.max.y - bbox.min.y) * 2.0 + 1.0);
        let step_z = 1.0 / ((bbox.max.z - bbox.min.z) * 2.0 + 1.0);

        if step_x < 0.0 || step_y < 0.0 || step_z < 0.0 {
            return 0.0;
        }

        let offset_x = (1.0 - (1.0 / step_x).floor() * step_x) / 2.0;
        let offset_z = (1.0 - (1.0 / step_z).floor() * step_z) / 2.0;

        let mut visible_points = 0;
        let mut total_points = 0;

        let mut k = 0.0;
        while k <= 1.0 {
            let mut l = 0.0;
            while l <= 1.0 {
                let mut m = 0.0;
                while m <= 1.0 {
                    let n = bbox.min.x + (bbox.max.x - bbox.min.x) * k;
                    let o = bbox.min.y + (bbox.max.y - bbox.min.y) * l;
                    let p = bbox.min.z + (bbox.max.z - bbox.min.z) * m;

                    let vec3d = Vector3::new(n + offset_x, o, p + offset_z);

                    if world
                        .clip(&sculith_world::clip::ClipContext::new(
                            vec3d,
                            *explosion_pos,
                            sculith_world::clip::ClipBlock::Collider,
                            sculith_world::clip::ClipFluid::None,
                        ))
                        .is_miss
                    {
                        visible_points += 1;
                    }

                    total_points += 1;
                    m += step_z;
                }
                l += step_y;
            }
            k += step_x;
        }

        if total_points == 0 {
            return 0.0;
        }

        visible_points as f32 / total_points as f32
    }

    /// Returns the removed block count
    pub fn explode(&self, world: &Arc<World>) -> u32 {
        self.damage_entities(world);

        match self.block_interaction {
            BlockInteraction::Keep => 0,
            BlockInteraction::TriggerBlock => {
                let blocks = self.get_blocks_to_destroy(world, None);
                for (pos, (block, _state)) in &blocks {
                    let sculith_block = world.block_registry.block_behaviour(block.id);
                    if let Some(sculith_block) = sculith_block {
                        sculith_block.explode(ExplodeArgs {
                            world,
                            block,
                            position: pos,
                            explosion: self,
                        });
                    }
                }
                0
            }
            BlockInteraction::Destroy | BlockInteraction::DestroyWithDecay => {
                let center_pos = BlockPos::floored(self.pos.x, self.pos.y, self.pos.z);
                let mut event =
                    crate::plugin::api::events::block::block_explode::BlockExplodeEvent::new(
                        center_pos,
                        if self.power > 0.0 {
                            1.0 / self.power
                        } else {
                            1.0
                        },
                    );
                if let Some(server) = world.server.upgrade() {
                    server.plugin_manager.fire_blocking(&server, &mut event);
                }
                if event.cancelled {
                    return 0;
                }

                let shot = self
                    .source
                    .and_then(|source| source.cast_any().downcast_ref::<FireballEntity>());
                if shot.is_some_and(|shot| !shot.permits_terrain(world)) {
                    return 0;
                }
                let mut air = shot.map(|_| FxHashSet::default());
                let blocks = self.get_blocks_to_destroy(world, air.as_mut());
                let decay_drops = self.block_interaction == BlockInteraction::DestroyWithDecay;
                let explosion_radius = decay_drops.then_some(self.power);
                let mut drops = drops::Drops::new(world);

                for pos in blocks.keys() {
                    // Destroying an earlier block can already have broken this one as its
                    // support, and that break dropped the loot. Read what is still there.
                    let (block, state) = world.get_block_and_state(pos);
                    if state.is_air() {
                        continue;
                    }
                    let sculith_block = world.block_registry.block_behaviour(block.id);

                    if sculith_block.is_none_or(|s| s.should_drop_items_on_explosion()) {
                        let is_raining = world.is_raining();
                        let is_thundering = world.is_thundering();
                        let params = LootContextParameters {
                            block_state: Some(state),
                            explosion_radius,
                            position: Some(sculith_util::math::vector3::Vector3::new(
                                pos.0.x as f64,
                                pos.0.y as f64,
                                pos.0.z as f64,
                            )),
                            world_time: world.level_info.load().day_time as u64,
                            is_raining: Some(is_raining),
                            is_thundering: Some(is_thundering),
                            ..Default::default()
                        };
                        drops.collect(world, block, pos, &params);
                    }

                    world.set_block_state(pos, BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
                    world.close_container_screens_at(pos);

                    if let Some(sculith_block) = sculith_block {
                        sculith_block.explode(ExplodeArgs {
                            world,
                            block,
                            position: pos,
                            explosion: self,
                        });
                    }
                }
                drops.publish(world);
                if let (Some(shot), Some(air)) = (shot, air) {
                    shot.ignite_explosion(
                        world,
                        air.into_iter().chain(blocks.keys().copied()),
                        || rand::random_range(0..3) == 0,
                    );
                }
                blocks.len() as u32
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BlockInteraction, Explosion, ExplosionDamageCalculator, SimpleExplosionDamageCalculator,
    };
    use crate::{
        plugin::{
            BoxFuture, EventHandler, EventPriority,
            api::events::entity::entity_explode::EntityExplodeEvent,
            server::packet::PacketSentEvent,
        },
        server::Server,
    };
    use sculith_data::{Block, fluid::Fluid, particle::Particle, sound::Sound, tag};
    use sculith_util::math::{position::BlockPos, vector3::Vector3};
    use std::sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    };

    #[derive(Default)]
    struct BlastObserver {
        veto: AtomicBool,
        java: AtomicUsize,
        bedrock: Mutex<Vec<(i32, Vec<u8>)>>,
    }

    impl EventHandler<EntityExplodeEvent> for BlastObserver {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut EntityExplodeEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if self.veto.load(Relaxed) {
                    event.cancelled = true;
                }
            })
        }
    }

    impl EventHandler<PacketSentEvent> for BlastObserver {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            use sculith_protocol::{MultiVersionJavaPacket, java::client::play::CExplosion};

            Box::pin(async move {
                if let Some(java) = event.player.client.java() {
                    if event.packet_id == CExplosion::to_id(java.version.load()) {
                        self.java.fetch_add(1, Relaxed);
                    }
                } else if matches!(event.packet_id, 25 | 86 | 118 | 123) {
                    self.bedrock
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((event.packet_id, event.payload.to_vec()));
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explosions_drop_supported_blocks_once() -> Result<(), Box<dyn std::error::Error>> {
        use crate::{entity::item::ItemEntity, net::bedrock::mixed_content_session};
        use sculith_world::world::BlockFlags;

        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let (_server, world, _players, _client) = mixed_content_session(&folder, "all").await;
        let area = || (6..11).flat_map(|x| (6..11).map(move |z| (x, z)));
        for top in [&Block::TORCH, &Block::RAIL] {
            for (block, y) in [(&Block::DIRT, 100), (top, 101)] {
                for (x, z) in area() {
                    world.set_block_state(
                        &BlockPos::new(x, y, z),
                        block.default_state.id,
                        BlockFlags::FORCE_STATE,
                    );
                }
            }
            Explosion::new(
                4.0,
                Vector3::new(8.5, 101.5, 8.5),
                BlockInteraction::Destroy,
            )
            .explode(&world);
            let left = area()
                .filter(|&(x, z)| world.get_block(&BlockPos::new(x, 101, z)) == top)
                .count();
            let dropped: usize = world
                .entities
                .load()
                .iter()
                .filter_map(|entity| entity.cast_any().downcast_ref::<ItemEntity>())
                .map(|entity| {
                    let stack = entity
                        .get_item_stack()
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if stack.item.id == top.item_id {
                        usize::from(stack.item_count)
                    } else {
                        0
                    }
                })
                .sum();
            assert!(left < 25, "{} survived", top.name);
            assert_eq!(dropped, 25 - left, "{}", top.name);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explosion_effects_reach_each_edition_once_in_range_after_plugin_approval()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{entity::EntityBase, net::bedrock::mixed_content_session};
        use sculith_protocol::ConnectionState;
        use sculith_util::version::JavaMinecraftVersion::{V_26_3, V_26_4_1};

        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let (server, world, [bedrock, java], client) = mixed_content_session(&folder, "all").await;
        let connection = java.client.java().ok_or("Java")?;
        connection.connection_state.store(ConnectionState::Play);
        connection.set_player(java.clone());
        client.set_player(bedrock.clone());
        let observer = Arc::new(BlastObserver::default());
        server.plugin_manager.register::<PacketSentEvent, _>(
            observer.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<EntityExplodeEvent, _>(
            observer.clone(),
            EventPriority::Normal,
            true,
        );
        let center = Vector3::new(8.5, 100.125, 8.5);
        let blast = Explosion::new(3.0, center, BlockInteraction::Destroy);
        let wind = Explosion::new(1.2, center, BlockInteraction::TriggerBlock)
            .with_particles_and_sound(
                Particle::GustEmitterSmall,
                Particle::GustEmitterLarge,
                Sound::EntityWindChargeWindBurst,
            );
        let breeze = Explosion::new(3.0, center, BlockInteraction::TriggerBlock)
            .with_particles_and_sound(
                Particle::GustEmitterSmall,
                Particle::GustEmitterLarge,
                Sound::EntityBreezeWindBurst,
            );
        let drain = || {
            std::mem::take(
                &mut *observer
                    .bedrock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )
        };
        for (protocol, version) in [(2225, V_26_3), (2259, V_26_4_1)] {
            client.protocol_version.store(protocol, Relaxed);
            connection.version.store(version);
            for (distance, veto) in [(64.01, false), (64.0, true), (64.0, false)] {
                bedrock
                    .get_entity()
                    .set_pos(center.add_raw(distance, 0.0, 0.0));
                java.get_entity()
                    .set_pos(center.add_raw(-distance, 0.0, 0.0));
                observer.veto.store(veto, Relaxed);
                // Signed VarInts for 2025, 3614 and 3610 in gophertunnel.
                for (source, event, name) in [
                    (&blast, [0xd2, 0x1f], "explode"),
                    (&wind, [0xbc, 0x38], "wind_charge.burst"),
                    (&breeze, [0xb4, 0x38], "breeze_wind_charge.burst"),
                ] {
                    assert_eq!(world.try_run_explosion(source, || true), !veto);
                    bedrock.client.packets_seen().await;
                    java.client.packets_seen().await;
                    let visible = !veto && distance <= 64.0;
                    assert_eq!(observer.java.swap(0, Relaxed), usize::from(visible));
                    if !visible {
                        assert!(drain().is_empty());
                        continue;
                    }
                    let mut particles = event.to_vec();
                    let mut sound = vec![u8::try_from(name.len())?];
                    sound.extend_from_slice(name.as_bytes());
                    for axis in [8.5f32, 100.125, 8.5] {
                        particles.extend(axis.to_le_bytes());
                        sound.extend(axis.to_le_bytes());
                    }
                    particles.push(0);
                    // ExtraData -1, actor ":", local adult sound, no source or fire position.
                    sound.extend([1, 1, b':']);
                    sound.extend([0; 11]);
                    assert_eq!(drain(), [(25, particles), (123, sound)]);
                }
            }
        }
        connection.clear_player();
        client.clear_player();
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    #[test]
    fn tnt_minecart_rail_protection_covers_every_rail_type() {
        for rail in [
            &Block::RAIL,
            &Block::POWERED_RAIL,
            &Block::DETECTOR_RAIL,
            &Block::ACTIVATOR_RAIL,
        ] {
            assert!(Explosion::is_rail(rail));
        }
        assert!(!Explosion::is_rail(&Block::STONE));
    }

    #[tokio::test]
    async fn ground_level_blast_has_full_exposure_until_a_wall_intervenes()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::Entity;
        use sculith_data::entity::EntityType;
        use sculith_util::math::vector2::Vector2;
        use sculith_world::chunk::ChunkData;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let chunk = ChunkData::empty_sync(0, 0);
        world
            .level
            .loaded_chunks
            .entry(Vector2::new(0, 0))
            .or_insert_with(|| chunk.clone());
        let target = Entity::new(
            world.clone(),
            Vector3::new(8.5, 80.0, 8.5),
            &EntityType::PLAYER,
        );
        let target = crate::entity::living::LivingEntity::new(target);
        let exposure =
            |x, y| Explosion::calculate_exposure(&Vector3::new(x, y, 8.5), &target.entity, &world);
        for x in 7..=14 {
            chunk.set_block_absolute_y(x, 79, 8, Block::STONE.default_state.id);
        }
        // Creeper, end crystal, then the slightly raised primed TNT centre.
        for (x, y, power, expected) in [
            (11.5, 80.0, 3.0, 16.75),
            (10.5, 80.0, 6.0, 65.166_67),
            (10.5, 80.06125, 4.0, 37.741_8),
        ] {
            let blast = Explosion::new(power, Vector3::new(x, y, 8.5), BlockInteraction::Keep);
            let seen = exposure(x, y);
            assert!((seen - 1.0).abs() < f32::EPSILON);
            let damage = super::DefaultExplosionDamageCalculator
                .get_entity_damage_amount(&blast, &target, seen);
            assert!((damage - expected).abs() < 0.001, "power {power}: {damage}");
        }
        chunk.set_block_absolute_y(9, 80, 8, Block::STONE.default_state.id);
        // At three blocks even the highest ray crosses the far edge of the
        // wall (x = 10) below y = 81. At five blocks the top row clears it.
        assert!(exposure(11.5, 80.0).abs() < f32::EPSILON);
        assert!((exposure(13.5, 80.0) - 0.2).abs() < f32::EPSILON);
        chunk.set_block_absolute_y(9, 81, 8, Block::STONE.default_state.id);
        assert!(exposure(11.5, 80.0).abs() < f32::EPSILON);
        assert!(exposure(13.5, 80.0).abs() < f32::EPSILON);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn floor_blasts_damage_both_survival_players_at_equal_range()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::decoration::end_crystal::EndCrystalEntity;
        use crate::entity::mob::creeper::CreeperEntity;
        use crate::entity::tnt::TNTEntity;
        use crate::entity::{Entity, EntityBase};
        use crate::net::bedrock::mixed_content_session;
        use sculith_data::damage::DamageType;
        use sculith_data::entity::EntityType;
        use sculith_util::Difficulty;
        use sculith_world::world::BlockFlags;

        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let (server, world, [bedrock, java], client) = mixed_content_session(&folder, "all").await;
        world.set_difficulty(Difficulty::Normal);
        // Keep the same flat floor through all three explosions.
        for x in 4..=12 {
            for z in 7..=9 {
                world.set_block_state(
                    &BlockPos::new(x, 99, z),
                    Block::OBSIDIAN.default_state.id,
                    BlockFlags::FORCE_STATE,
                );
            }
        }

        let center = Vector3::new(8.5, 100.0, 8.5);
        let prepare = |range: f64, kind| {
            for (player, dx) in [(&bedrock, -range), (&java, range)] {
                player
                    .get_entity()
                    .set_pos(Vector3::new(8.5 + dx, 100.0, 8.5));
                // Report the whole hit even when it would kill a 20 HP player.
                let living = &player.living_entity;
                living.record_max_health(100.0);
                living.set_health(100.0);
                living.hurt_cooldown.store(0, Relaxed);
                living.last_damage_taken.store(0.0);
            }
            Entity::new(world.clone(), center, kind)
        };
        let check = |expected: f32| {
            for player in [&bedrock, &java] {
                let living = &player.living_entity;
                let raw = living.last_damage_taken.load();
                let lost = 100.0 - living.health.load();
                assert!(
                    (raw - expected).abs() < 0.001,
                    "expected {expected}, hit {raw}"
                );
                assert!(
                    (lost - expected).abs() < 0.001,
                    "expected {expected}, lost {lost}"
                );
            }
        };

        let creeper = CreeperEntity::new(prepare(3.0, &EntityType::CREEPER));
        assert!(world.spawn_entity(creeper.clone()));
        creeper.explode();
        check(16.75);

        let crystal = Arc::new(EndCrystalEntity::new(prepare(
            2.0,
            &EntityType::END_CRYSTAL,
        )));
        assert!(world.spawn_entity(crystal.clone()));
        assert!(crystal.damage_with_context(
            crystal.as_ref(),
            1.0,
            DamageType::GENERIC,
            None,
            None,
            None,
        ));
        check(65.166_67);

        let tnt = Arc::new(TNTEntity::new(
            prepare(2.0, &EntityType::TNT),
            TNTEntity::DEFAULT_POWER,
            1,
        ));
        assert!(world.spawn_entity(tnt.clone()));
        tnt.tick(tnt.as_ref(), &server);
        check(37.741_8);

        world.players.store(Arc::default());
        java.client.java().ok_or("missing Java client")?.close();
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn large_fireball_rays_keep_reached_air_separate_from_block_damage()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::Entity;
        use sculith_data::entity::EntityType;
        use sculith_util::math::vector2::Vector2;
        use sculith_world::chunk::ChunkData;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        world
            .level
            .loaded_chunks
            .entry(Vector2::new(0, 0))
            .or_insert_with(|| ChunkData::empty_sync(0, 0));
        let center = BlockPos::new(8, 80, 8);
        let origin = center.to_centered_f64();
        let shot =
            super::FireballEntity::new(Entity::new(world.clone(), origin, &EntityType::FIREBALL));
        let blast = Explosion::new(1.0, origin, BlockInteraction::Destroy).with_source(&shot);
        let mut air = super::FxHashSet::default();
        let damaged = blast.get_blocks_to_destroy(&world, Some(&mut air));
        assert!(damaged.is_empty());
        assert!(air.contains(&center));
        assert!(!air.contains(&BlockPos::new(8, 80, 15)));
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn wind_burst_explosion_uses_large_gust_particle_and_immune_block_resistance()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let explosion = Explosion::new(
            3.5,
            Vector3::new(0.0, 64.0, 0.0),
            BlockInteraction::TriggerBlock,
        )
        .with_particles_and_sound(
            Particle::GustEmitterSmall,
            Particle::GustEmitterLarge,
            Sound::EntityWindChargeWindBurst,
        );
        assert!(!explosion.is_small());
        assert_eq!(explosion.particle(), Particle::GustEmitterLarge);
        assert_eq!(explosion.sound(), Sound::EntityWindChargeWindBurst);

        let calc = SimpleExplosionDamageCalculator::new(
            true,
            false,
            Some(1.2),
            Some(&tag::Block::MINECRAFT_BLOCKS_WIND_CHARGE_EXPLOSIONS),
        );
        let pos = BlockPos::new(0, 64, 0);
        let empty_fluid = &Fluid::EMPTY.states[0];
        assert_eq!(
            calc.get_block_explosion_resistance(
                &explosion,
                &world,
                &pos,
                &Block::BEDROCK,
                empty_fluid
            ),
            Some(3_600_000.0)
        );
        assert_eq!(
            calc.get_block_explosion_resistance(
                &explosion,
                &world,
                &pos,
                &Block::LEVER,
                empty_fluid
            ),
            None
        );
        assert!(calc.should_block_explode(&explosion, &world, &pos, &Block::LEVER, 1.0));

        world.level.shutdown().await;
        Ok(())
    }
}
