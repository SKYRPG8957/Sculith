use super::{EnderDragonEntity, EnderDragonPhase, NODE_REACH_SQ, Vector3Ext, find_path};
use crate::entity::{EntityBase, player::Player};
use crate::world::end_podium::PODIUM_PILLAR_HEIGHT;
use sculith_data::damage::DamageType;
use sculith_util::math::vector3::Vector3;
use sculith_world::chunk::ChunkHeightmapType;
use std::sync::{Arc, atomic::Ordering};

impl EnderDragonEntity {
    pub(super) fn podium(&self) -> Vector3<f64> {
        let origin = self
            .fight_origin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
        let world = self.get_entity().world.load();
        let top = world.get_heightmap_height(
            ChunkHeightmapType::MotionBlockingNoLeaves,
            origin.x,
            origin.z,
        );
        // The fight stores the base of the bedrock pillar. The heightmap
        // stores the last occupied block, while the landing target is above it.
        let y = if top > world.min_y {
            top + 1
        } else {
            origin.y + PODIUM_PILLAR_HEIGHT
        };
        Vector3::new(
            f64::from(origin.x) + 0.5,
            f64::from(y),
            f64::from(origin.z) + 0.5,
        )
    }

    pub(super) fn crystal_count(&self) -> i32 {
        let world = self.get_entity().world.load();
        world.dragon_fight.as_ref().map_or(0, |fight| {
            fight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .alive_crystals()
                .max(0)
        })
    }

    pub(super) fn flight_target(&self) -> Option<Vector3<f64>> {
        *self
            .target_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn set_flight_target(&self, target: Option<Vector3<f64>>) {
        *self
            .target_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = target;
    }

    pub(super) fn needs_new_target(&self) -> bool {
        let entity = self.get_entity();
        let pos = entity.pos.load();
        let distance = self
            .flight_target()
            .map_or(0.0, |p| pos.distance_squared(p));
        !(NODE_REACH_SQ..=22500.0).contains(&distance)
            || entity.horizontal_collision.load(Ordering::Relaxed)
            || entity.vertical_collision.load(Ordering::Relaxed)
    }

    pub(super) fn route_to(&self, from: usize, to: usize) {
        let path = {
            let nodes = self
                .nodes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            find_path(&nodes, from, to, None)
        };
        *self
            .target_node
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = to;
        *self
            .path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = path;
    }

    pub(super) fn advance_path(&self) -> bool {
        let index = {
            let mut path = self
                .path
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if path.is_empty() {
                return false;
            }
            path.remove(0)
        };
        let node = self
            .nodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[index];
        let Some(node) = node else {
            return false;
        };
        let y = node.y + rand::random_range(0.0..20.0);
        self.set_flight_target(Some(Vector3::new(node.x, y, node.z)));
        true
    }

    pub(super) fn start_orbit(&self, crystals: i32) {
        let from = self.find_closest_node();
        let mut destination = from as i32;
        let mut clockwise = self
            .holding_pattern_clockwise
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if rand::random_range(0..8) == 0 {
            *clockwise = !*clockwise;
            destination += 6;
        }
        destination += if *clockwise { 1 } else { -1 };
        drop(clockwise);

        let to = if crystals > 0 {
            destination.rem_euclid(12) as usize
        } else {
            (destination - 12).rem_euclid(8) as usize + 12
        };
        self.route_to(from, to);
        self.advance_path();
    }

    pub(super) fn forward(&self) -> Vector3<f64> {
        let yaw = f64::from(self.get_entity().yaw.load().to_radians());
        Vector3::new(yaw.sin(), 0.0, -yaw.cos())
    }

    pub(super) fn nearest_player(
        &self,
        center: Vector3<f64>,
        range: f64,
        accept: impl Fn(&Player) -> bool,
    ) -> Option<Arc<Player>> {
        let living = &self.mob_entity.living_entity;
        let world = living.entity.world.load();
        world
            .players
            .load()
            .iter()
            .filter_map(|player| {
                let distance = player.get_entity().pos.load().distance_squared(center);
                (distance < range * range && living.can_attack(player.as_ref()) && accept(player))
                    .then_some((distance, player))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, player)| player.clone())
    }

    pub(super) fn start_strafe(&self, player: &Player) {
        *self
            .target_player
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(player.gameprofile.id);
        self.set_phase(EnderDragonPhase::Strafing);
    }

    pub(crate) fn on_crystal_destroyed(&self, crystal: &dyn EntityBase, attacker: Option<&Player>) {
        let nearby = if attacker.is_none() {
            self.nearest_player(crystal.get_entity().pos.load(), 64.0, |_| true)
        } else {
            None
        };
        let player = attacker.or(nearby.as_deref());
        let linked = {
            let mut current = self
                .healing_crystal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            current.take_if(|link| {
                link.upgrade()
                    .is_some_and(|actor| std::ptr::eq(actor.get_entity(), crystal.get_entity()))
            })
        };
        // The normal explosion has already run. A stronger hit this tick
        // takes precedence via the dragon's usual damage cooldown.
        if linked.is_some()
            && let Some(head) = self.parts.first()
        {
            let damage = if player.is_some() {
                DamageType::PLAYER_EXPLOSION
            } else {
                DamageType::EXPLOSION
            };
            head.damage_with_context(
                head.as_ref(),
                10.0,
                damage,
                None,
                Some(crystal),
                player.map(|p| p as &dyn EntityBase),
            );
        }
        if self.current_phase() == EnderDragonPhase::Circling
            && let Some(player) = player
            && self.mob_entity.living_entity.can_attack(player)
        {
            self.start_strafe(player);
        }
    }
}
