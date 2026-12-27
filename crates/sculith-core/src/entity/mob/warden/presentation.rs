use super::WardenEntity;
use crate::{
    entity::{
        Entity, EntityBase,
        player::{Player, bedrock_dimension_id},
    },
    world::{World, entity_tracker::TrackedEntity},
};
use sculith_data::{particle::Particle, sound::Sound};
use sculith_protocol::{
    IdOr,
    bedrock::client::{CPlaySound, CSpawnParticleEffect},
    codec::{var_int::VarInt, var_long::VarLong},
    java::client::play::{CParticle, CSoundEffect},
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use std::sync::{Arc, atomic::Ordering::Acquire};

struct Audience<'a> {
    actor: &'a Entity,
    world: Arc<World>,
    tracked: Arc<TrackedEntity>,
}

impl<'a> Audience<'a> {
    fn new(actor: &'a Entity) -> Option<Self> {
        let world = actor.world.load_full();
        let tracked = world.entity_tracker.get_tracked_entity(actor.entity_id)?;
        if !tracked.has_viewers() || !std::ptr::eq(tracked.entity.get_entity(), actor) {
            return None;
        }
        Some(Self {
            actor,
            world,
            tracked,
        })
    }

    // A pairing may briefly outlive a world transfer or a terrain subscription.
    fn in_range(&self, player: &Player, pos: Vector3<f64>, radius: f64) -> bool {
        let viewer = player.get_entity();
        let actor_chunk = self.actor.chunk_pos.load();
        let effect_chunk = BlockPos::floored_v(pos).chunk_position();
        let watched = player.watched_section.load();
        !self.actor.is_removed()
            && !viewer.is_removed()
            && player.initial_spawn_complete.load(Acquire)
            && !player.client.closed()
            && Arc::ptr_eq(&self.actor.world.load(), &self.world)
            && Arc::ptr_eq(&viewer.world.load(), &self.world)
            && watched.is_within_distance(actor_chunk.x, actor_chunk.y)
            && watched.is_within_distance(effect_chunk.x, effect_chunk.y)
            && viewer.pos.load().squared_distance_to_vec(&pos) <= radius * radius
    }
}

// Bedrock's own emerge, sniff, roar and tendril animations already play their sounds.
// These events use the named entries from both vanilla 1.26.60 and 1.26.70 sounds.json.
const fn bedrock_sound(sound: Sound) -> Option<&'static str> {
    match sound {
        Sound::EntityWardenSonicCharge => Some("mob.warden.sonic_charge"),
        Sound::EntityWardenSonicBoom => Some("mob.warden.sonic_boom"),
        Sound::EntityWardenListening => Some("mob.warden.listening"),
        Sound::EntityWardenListeningAngry => Some("mob.warden.listening_angry"),
        Sound::EntityWardenAttackImpact => Some("mob.warden.attack"),
        Sound::EntityWardenStep => Some("mob.warden.step"),
        _ => None,
    }
}

impl WardenEntity {
    pub(super) fn warden_sound(&self, sound: Sound, volume: f32) {
        let actor = self.get_entity();
        if actor.is_silent() {
            return;
        }
        let Some(audience) = Audience::new(actor) else {
            return;
        };
        let pos = actor.pos.load();
        let java = CSoundEffect::new(
            IdOr::Id(sound as u16),
            self.sound_source(),
            &pos,
            volume,
            1.0,
            rand::random(),
        );
        let heard = |p: &Player| audience.in_range(p, pos, f64::from(volume.max(1.0)) * 16.0);
        if let Some(sound) =
            bedrock_sound(sound).and_then(|name| CPlaySound::new(name.into(), &pos, volume, 1.0))
        {
            audience
                .tracked
                .send_to_tracking_players_filtered_editioned(&java, &sound, &audience.world, heard);
        } else {
            audience
                .tracked
                .send_to_tracking_players_filtered(&java, &audience.world, heard);
        }
    }

    pub(super) fn sonic_beam(&self, start: Vector3<f64>, direction: Vector3<f64>, length: f64) {
        let Some(audience) = Audience::new(self.get_entity()) else {
            return;
        };
        let Ok(dimension) = u8::try_from(bedrock_dimension_id(&audience.world.dimension)) else {
            return;
        };
        let mut bedrock = CSpawnParticleEffect {
            dimension,
            actor_id: VarLong(-1),
            position: Vector3::default(),
            effect_name: "minecraft:sonic_explosion".into(),
            molang_variables: None,
        };
        // Java's wave continues six blocks past the target. Use the same world points
        // on Bedrock, never positions relative to an actor that might have moved.
        for step in 1..length.floor() as i32 + 7 {
            let pos = start + direction * f64::from(step);
            bedrock.position = pos.to_f32_lossy();
            let java = CParticle::new(
                false,
                false,
                pos,
                Vector3::default(),
                0.0,
                1,
                VarInt(i32::from(Particle::SonicBoom.to_id())),
                &[],
            );
            audience
                .tracked
                .send_to_tracking_players_filtered_editioned(
                    &java,
                    &bedrock,
                    &audience.world,
                    |p| audience.in_range(p, pos, 32.0),
                );
        }
    }
}
