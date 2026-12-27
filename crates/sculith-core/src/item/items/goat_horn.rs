use sculith_data::item_stack::ItemStack;
use sculith_util::random::{RandomImpl, legacy_rand::LegacyRand};
use std::{any::Any, borrow::Cow};

use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use sculith_data::data_component_impl::{CustomDataImpl, InstrumentImpl};
use sculith_data::game_event::GameEvent;
use sculith_data::instrument::Instrument;
use sculith_data::item::Item;
use sculith_data::sound::SoundCategory;
use sculith_data::statistic::StatisticCategory;
use sculith_protocol::{bedrock::client::CLevelSoundEvent, codec::var_int::VarInt};
use sculith_util::{GameMode, Hand};

pub struct GoatHornItem;

#[cfg(test)]
mod tests;

impl ItemMetadata for GoatHornItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::GOAT_HORN.id])
    }
}

impl ItemBehaviour for GoatHornItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(
        &self,
        item: &Item,
        player: &Player,
        _yaw: f32,
        _pitch: f32,
        hand: Hand,
    ) {
        let stack = player.inventory().get_stack_in_hand(hand);
        if stack.is_empty()
            || stack.item.id != item.id
            || player.gamemode.load() == GameMode::Spectator
        {
            return;
        }
        let Some(instrument) = stack
            .get_data_component::<InstrumentImpl>()
            .and_then(|inst| Instrument::from_name(&inst.instrument))
            .or_else(|| {
                stack
                    .get_data_component::<CustomDataImpl>()
                    .and_then(|custom| {
                        custom
                            .data
                            .get_string("instrument")
                            .or_else(|| custom.data.get_string("Instrument"))
                    })
                    .and_then(Instrument::from_name)
            })
        else {
            return;
        };

        let duration = i32::try_from(instrument.use_duration_ticks()).unwrap_or(i32::MAX);
        let volume = instrument.range() / 16.0;
        let world = player.world();
        let pos = player.position();

        let cooldown_group = stack
            .get_use_cooldown()
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| item.registry_key.to_string());
        if player.is_on_cooldown(&cooldown_group) {
            return;
        }

        let mut source = player.eye_position().to_f32_lossy();
        source.y -= 0.1;
        // Claim the cooldown before active-hand metadata or a packet hook can re-enter use.
        let cooldown = player.record_item_cooldown(cooldown_group.clone(), duration);
        player.living_entity.set_active_hand(hand, stack, duration);
        player.send_current_item_cooldown(cooldown_group, cooldown);
        world.play_sound_raw(
            instrument.sound() as u16,
            SoundCategory::Records,
            &pos,
            volume,
            1.0,
        );
        // Bedrock names these events in horn variant order, not Java registry order.
        let sound = CLevelSoundEvent {
            sound_event: match instrument {
                Instrument::PonderGoatHorn => "horn_call0",
                Instrument::SingGoatHorn => "horn_call1",
                Instrument::SeekGoatHorn => "horn_call2",
                Instrument::FeelGoatHorn => "horn_call3",
                Instrument::AdmireGoatHorn => "horn_call4",
                Instrument::CallGoatHorn => "horn_call5",
                Instrument::YearnGoatHorn => "horn_call6",
                Instrument::DreamGoatHorn => "horn_call7",
            }
            .to_owned(),
            position: source,
            data: VarInt(-1),
            actor_identifier: "minecraft:player".to_owned(),
            is_baby: false,
            is_global: false,
            actor_unique_id: i64::from(player.entity_id()),
            fire_at_position: None,
        };
        for listener in world.get_nearby_players(pos, f64::from(instrument.range())) {
            if let Some(client) = listener.client.bedrock()
                && std::sync::Arc::ptr_eq(&listener.world(), &world)
            {
                client.try_enqueue_client_packet(&sound);
            }
        }
        world.emit_game_event(GameEvent::InstrumentPlay.name(), pos);
        if item.id == Item::GOAT_HORN.id {
            player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);
        }
    }

    fn get_use_duration(&self) -> i32 {
        Instrument::PonderGoatHorn.use_duration_ticks() as i32
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl GoatHornItem {
    /// Java chooses from the regular or screaming instrument tag using
    /// RandomSource.createThreadLocalInstance(UUID.hashCode()). Both horns match.
    pub(crate) fn from_goat(uuid: uuid::Uuid, screaming: bool) -> ItemStack {
        let (high, low) = uuid.as_u64_pair();
        let halves = high ^ low;
        let hash = (halves ^ (halves >> 32)) as i32;
        let mut random = LegacyRand::from_seed(i64::from(hash) as u64);
        let instruments = if screaming {
            [
                Instrument::AdmireGoatHorn,
                Instrument::CallGoatHorn,
                Instrument::YearnGoatHorn,
                Instrument::DreamGoatHorn,
            ]
        } else {
            [
                Instrument::PonderGoatHorn,
                Instrument::SingGoatHorn,
                Instrument::SeekGoatHorn,
                Instrument::FeelGoatHorn,
            ]
        };
        let instrument = instruments[random.next_bounded_i32(4) as usize];
        let mut stack = ItemStack::new(1, &Item::GOAT_HORN);
        stack.set_data_component(InstrumentImpl {
            instrument: Cow::Borrowed(instrument.asset_id()),
        });
        stack
    }

    pub const USE_DURATION: i32 = Instrument::PonderGoatHorn.use_duration_ticks() as i32;
}
