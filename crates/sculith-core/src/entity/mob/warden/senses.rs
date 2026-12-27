use super::{WardenEntity, behavior::Action};
use crate::{
    entity::{EntityBase, mob::Mob},
    plugin::api::events::entity::warden_anger_change::WardenAngerChangeEvent,
    world::{
        World,
        game_event::{
            GameEventContext, GameEventListener, vibration_occluded, vibration_source_allowed,
        },
    },
};
use sculith_data::{
    entity::{EntityPose, EntityStatus, EntityType},
    game_event::GameEvent,
    sound::Sound,
    tag::{self, Taggable},
    tracked_data,
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_protocol::{bedrock::server::ActorEventID, codec::var_int::VarInt};
use sculith_util::{GameMode, math::vector3::Vector3};
use std::sync::{Arc, MutexGuard, PoisonError};
use uuid::Uuid;

pub(super) const ANGRY: i32 = 80;
const MAX_ANGER: i32 = 150;
const MAX_SUSPECTS: usize = 64;

struct Signal {
    origin: Vector3<f64>,
    source: Option<Uuid>,
    projectile: bool,
    distance: f64,
    posted: i64,
    delay: u8,
}

#[derive(Default)]
pub(super) struct Senses {
    // Only identities survive travel and unload. Never retain the source entity or its world.
    suspects: Vec<(Uuid, i32)>,
    signal: Option<Signal>,
    vibration_cooldown: u8,
    recent_projectile: u8,
    touch_cooldown: u8,
    pub(super) disturbance: Option<(Vector3<f64>, u8)>,
    pub(super) sniff_cooldown: u8,
    pub(super) boom_cooldown: u8,
    pub(super) melee_cooldown: u8,
    pub(super) action: Action,
    pub(super) started: i32,
}

impl Senses {
    pub(super) fn anger(&self, id: Uuid) -> i32 {
        self.suspects
            .iter()
            .find(|entry| entry.0 == id)
            .map_or(0, |entry| entry.1)
    }

    fn store(&mut self, id: Uuid, level: i32) {
        if let Some(entry) = self.suspects.iter_mut().find(|entry| entry.0 == id) {
            entry.1 = level;
        } else if self.suspects.len() < MAX_SUSPECTS {
            self.suspects.push((id, level));
        } else if let Some(least) = self.suspects.iter_mut().min_by_key(|entry| entry.1)
            && least.1 < level
        {
            *least = (id, level);
        }
    }

    fn can_receive(&self, now: i64, distance: f64) -> bool {
        self.vibration_cooldown == 0
            && self
                .signal
                .as_ref()
                .is_none_or(|old| old.posted == now && old.distance > distance)
    }

    fn tick(&mut self, now: i64, decay: bool) -> Option<Signal> {
        for timer in [
            &mut self.touch_cooldown,
            &mut self.vibration_cooldown,
            &mut self.recent_projectile,
            &mut self.sniff_cooldown,
            &mut self.boom_cooldown,
            &mut self.melee_cooldown,
        ] {
            *timer = timer.saturating_sub(1);
        }
        if let Some((_, left)) = &mut self.disturbance {
            *left = left.saturating_sub(1);
            if *left == 0 {
                self.disturbance = None;
            }
        }
        if decay {
            self.suspects.retain_mut(|(_, level)| {
                *level -= 1;
                *level > 0
            });
        }
        let signal = self.signal.as_mut()?;
        if signal.posted >= now {
            return None;
        }
        signal.delay = signal.delay.saturating_sub(1);
        if signal.delay != 0 {
            return None;
        }
        self.vibration_cooldown = 40;
        self.signal.take()
    }
}

fn inside_border(world: &World, pos: Vector3<f64>) -> bool {
    world
        .worldborder
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_within_bounds(pos.x, pos.z, 0.0)
}

impl GameEventListener for WardenEntity {
    fn listener_position(&self) -> Vector3<f64> {
        self.get_eye_pos()
    }

    fn listener_radius(&self) -> i32 {
        16
    }

    fn handle_game_event(
        &self,
        world: &World,
        event: GameEvent,
        context: &GameEventContext<'_>,
        origin: Vector3<f64>,
    ) -> bool {
        if !tag::GameEvent::MINECRAFT_WARDEN_CAN_LISTEN
            .0
            .contains(&event.name())
            || !self.alert()
            || !vibration_source_allowed(event, context)
        {
            return false;
        }
        let eye = self.listener_position();
        let distance = (origin - eye).length();
        let now = world.get_world_age();
        if !self.senses().can_receive(now, distance) || !inside_border(world, origin) {
            return false;
        }
        let mut source = None;
        let mut projectile = false;
        if let Some(actor) = context.source_entity {
            if let Some(owner) = actor.get_projectile_owner() {
                source = owner.uuid();
                projectile = source.is_some();
            } else if actor.get_living_entity().is_some() {
                if !self.valid_suspect(actor) {
                    return false;
                }
                source = Some(actor.get_entity().entity_uuid);
            }
            // Entity.move posts STEP with the supporting block as its affected state.
            if event == GameEvent::Step
                && world
                    .get_block(&actor.get_entity().get_on_pos())
                    .has_tag(&tag::Block::MINECRAFT_DAMPENS_VIBRATIONS)
            {
                return false;
            }
        }
        if vibration_occluded(world, origin, eye) {
            return false;
        }
        let mut senses = self.senses();
        if !senses.can_receive(now, distance) {
            return false;
        }
        senses.signal = Some(Signal {
            origin,
            source,
            projectile,
            distance,
            posted: now,
            delay: distance.floor() as u8,
        });
        true
    }
}

impl WardenEntity {
    pub(super) fn senses(&self) -> MutexGuard<'_, Senses> {
        self.senses.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn alert(&self) -> bool {
        !self.mob_entity.is_no_ai()
            && self.mob_entity.living_entity.is_alive()
            && !matches!(
                self.get_entity().pose.load(),
                EntityPose::Digging | EntityPose::Emerging
            )
    }

    pub(super) fn valid_suspect(&self, actor: &dyn EntityBase) -> bool {
        let entity = actor.get_entity();
        if entity.entity_type == &EntityType::WARDEN
            || entity.entity_type == &EntityType::ARMOR_STAND
            || actor.get_player().is_some_and(|player| {
                !matches!(
                    player.gamemode.load(),
                    GameMode::Survival | GameMode::Adventure
                )
            })
            || !self.mob_entity.living_entity.can_attack(actor)
            || actor.is_allied_to(self)
        {
            return false;
        }
        inside_border(&self.get_entity().world.load(), entity.pos.load())
    }

    pub(super) fn resolve(&self, id: Uuid) -> Option<Arc<dyn EntityBase>> {
        let world = self.get_entity().world.load();
        world
            .get_player_by_uuid(id)
            .map(|player| player as Arc<dyn EntityBase>)
            .or_else(|| world.get_entity_by_uuid(id))
            .filter(|actor| self.valid_suspect(actor.as_ref()))
    }

    pub(super) fn angriest(&self) -> Option<Arc<dyn EntityBase>> {
        let suspects = {
            let senses = self.senses();
            if !senses.suspects.iter().any(|(_, level)| *level >= ANGRY) {
                return None;
            }
            senses.suspects.clone()
        };
        suspects
            .into_iter()
            .filter(|(_, level)| *level >= ANGRY)
            .filter_map(|(id, level)| self.resolve(id).map(|actor| (actor, level)))
            .max_by_key(|(actor, level)| (actor.get_player().is_some(), *level))
            .map(|(actor, _)| actor)
    }

    fn sync_anger(&self) {
        let target = self.mob_entity.get_target();
        let value = {
            let state = self.senses();
            target.map_or_else(
                || {
                    state
                        .suspects
                        .iter()
                        .map(|entry| entry.1)
                        .max()
                        .unwrap_or(0)
                },
                |actor| state.anger(actor.get_entity().entity_uuid),
            )
        };
        self.get_entity()
            .set_synced_data(tracked_data::warden::CLIENT_ANGER_LEVEL, VarInt(value));
    }

    pub(super) fn increase_anger(&self, actor: &dyn EntityBase, amount: i32, sound: bool) -> bool {
        if !self.alert() || !self.valid_suspect(actor) {
            return false;
        }
        let target = actor.get_entity();
        let id = target.entity_uuid;
        let old = self.senses().anger(id);
        let mut change = WardenAngerChangeEvent {
            entity_id: self.get_entity().entity_id,
            target_id: target.entity_id,
            old_anger: old,
            new_anger: (old + amount).min(MAX_ANGER),
            cancelled: false,
        };
        if let Some(server) = self.get_entity().world.load_full().server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut change);
        }
        if change.cancelled || !self.alert() || !self.valid_suspect(actor) {
            return false;
        }
        let new = change.new_anger.clamp(0, MAX_ANGER);
        {
            let mut senses = self.senses();
            if senses.anger(id) != old {
                return false;
            }
            if new == 0 {
                senses.suspects.retain(|(suspect, _)| *suspect != id);
            } else {
                senses.store(id, new);
            }
        }
        self.sync_anger();
        if sound {
            self.warden_sound(
                if new >= 40 {
                    Sound::EntityWardenListeningAngry
                } else {
                    Sound::EntityWardenListening
                },
                10.0,
            );
        }
        if new >= ANGRY
            && actor.get_player().is_some()
            && self
                .mob_entity
                .get_target()
                .is_some_and(|current| current.get_player().is_none())
        {
            self.set_mob_target(
                None,
                crate::plugin::api::events::entity::entity_target::TargetReason::ForgotTarget,
            );
        }
        new >= ANGRY
    }

    pub(super) fn investigate(&self, pos: Vector3<f64>) {
        if self.mob_entity.get_target().is_some() || self.angriest().is_some() {
            return;
        }
        let mut senses = self.senses();
        senses.disturbance = Some((pos, 100));
        senses.sniff_cooldown = 100;
    }

    pub(super) fn touch(&self, actor: &Arc<dyn EntityBase>) {
        if !self.alert() || !self.valid_suspect(actor.as_ref()) {
            return;
        }
        {
            let mut state = self.senses();
            if state.touch_cooldown != 0 {
                return;
            }
            state.touch_cooldown = 20;
        };
        self.increase_anger(actor.as_ref(), 35, true);
        self.investigate(actor.get_entity().pos.load());
    }

    pub(super) fn tick_senses(&self, tick: i32) {
        let world = self.get_entity().world.load_full();
        let decay = tick % 20 == 0;
        let now = world.get_world_age();
        let arrival = self.senses().tick(now, decay);
        if decay {
            self.sync_anger();
        }
        let Some(signal) = arrival else {
            return;
        };
        world.send_entity_status(
            self.get_entity(),
            EntityStatus::TendrilsShiver,
            ActorEventID::VibrationDetected,
        );
        self.warden_sound(Sound::EntityWardenTendrilClicks, 5.0);
        let mut pos = signal.origin;
        let actor = signal.source.and_then(|id| self.resolve(id));
        if signal.projectile {
            let repeated = {
                let mut senses = self.senses();
                let repeated = senses.recent_projectile > 0;
                senses.recent_projectile = 100;
                repeated
            };
            if let Some(owner) = actor
                && owner
                    .get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&self.get_entity().pos.load())
                    < 30.0 * 30.0
            {
                if repeated {
                    pos = owner.get_entity().pos.load();
                }
                self.increase_anger(owner.as_ref(), if repeated { 35 } else { 10 }, true);
            }
        } else if let Some(source) = actor {
            self.increase_anger(source.as_ref(), 35, true);
        }
        self.investigate(pos);
    }

    pub(super) fn write_suspects(&self, nbt: &mut NbtCompound) {
        let mut anger = NbtCompound::new();
        let suspects = self
            .senses()
            .suspects
            .iter()
            .map(|(id, level)| {
                let mut entry = NbtCompound::new();
                entry.put_uuid("uuid", *id);
                entry.put_int("anger", *level);
                NbtTag::Compound(entry)
            })
            .collect();
        anger.put_list("suspects", suspects);
        nbt.put_compound("anger", anger);
    }

    pub(super) fn read_suspects(&self, nbt: &NbtCompound) {
        let mut state = Senses::default();
        if let Some(entries) = nbt
            .get_compound("anger")
            .and_then(|anger| anger.get_list("suspects"))
        {
            for entry in entries
                .iter()
                .take(MAX_SUSPECTS)
                .filter_map(NbtTag::extract_compound)
            {
                if let Some(id) = entry.get_uuid("uuid")
                    && id != self.get_entity().entity_uuid
                    && let Some(level @ 1..) = entry.get_int("anger")
                {
                    state.store(id, level.min(MAX_ANGER));
                }
            }
        }
        *self.senses() = state;
        self.sync_anger();
    }
}
