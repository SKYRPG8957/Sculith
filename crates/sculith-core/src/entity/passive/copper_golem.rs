mod antenna;
#[cfg(test)]
mod antenna_tests;
mod sorting;
#[cfg(test)]
mod sorting_tests;
mod weathering;
#[cfg(test)]
mod weathering_tests;

use std::sync::{
    Arc, Weak,
    atomic::{AtomicI32, AtomicI64, Ordering},
};

use sculith_data::BlockState;
use sculith_data::data_component_impl::EquipmentSlot;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::tag::{self, Taggable};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::codec::var_int::VarInt;
use sculith_util::math::position::BlockPos;

use crate::entity::{
    Entity, EntityBase,
    ai::goal::{
        look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal, swim::SwimGoal,
        wander_around::WanderAroundGoal,
    },
    custom_sound::CustomSound,
    mob::{Mob, MobEntity},
    player::Player,
};

use sculith_protocol::bedrock::client::{CSyncActorProperty, PropertySyncData};

pub(crate) static GOLEM_PROPERTIES: std::sync::LazyLock<CSyncActorProperty> =
    std::sync::LazyLock::new(|| {
        use sculith_nbt::tag::NbtTag;
        let property = |name: &str, values: &[&str]| {
            let mut def = NbtCompound::new();
            def.put_string("name", name.to_owned());
            if values.is_empty() {
                def.put_int("type", 2);
            } else {
                def.put_int("type", 3);
                def.put_list(
                    "enum",
                    values.iter().map(|&v| NbtTag::String(v.into())).collect(),
                );
            }
            NbtTag::Compound(def)
        };
        let mut definition = NbtCompound::new();
        definition.put_string("type", "minecraft:copper_golem".to_owned());
        definition.put_list(
            "properties",
            vec![
                property(
                    "minecraft:chest_interaction",
                    &["none", "take", "take_fail", "put", "put_fail"],
                ),
                property("minecraft:has_flower", &[]),
                property(
                    "minecraft:oxidation_level",
                    &["unoxidized", "exposed", "weathered", "oxidized"],
                ),
            ],
        );
        CSyncActorProperty { definition }
    });

pub const EQUIPMENT_SLOT_ANTENNA: EquipmentSlot = EquipmentSlot::SADDLE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum WeatherState {
    #[default]
    Unaffected = 0,
    Exposed = 1,
    Weathered = 2,
    Oxidized = 3,
}

impl WeatherState {
    #[must_use]
    pub const fn from_id(id: i32) -> Self {
        match id {
            1 => Self::Exposed,
            2 => Self::Weathered,
            3 => Self::Oxidized,
            _ => Self::Unaffected,
        }
    }

    #[must_use]
    pub const fn id(self) -> i32 {
        self as i32
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Unaffected => Self::Exposed,
            Self::Exposed => Self::Weathered,
            Self::Weathered | Self::Oxidized => Self::Oxidized,
        }
    }

    #[must_use]
    pub const fn previous(self) -> Self {
        match self {
            Self::Oxidized => Self::Weathered,
            Self::Weathered => Self::Exposed,
            Self::Exposed | Self::Unaffected => Self::Unaffected,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum CopperGolemState {
    #[default]
    Idle = 0,
    GettingItem = 1,
    GettingNoItem = 2,
    DroppingItem = 3,
    DroppingNoItem = 4,
}

impl CopperGolemState {
    #[must_use]
    pub const fn from_id(id: i32) -> Self {
        match id {
            1 => Self::GettingItem,
            2 => Self::GettingNoItem,
            3 => Self::DroppingItem,
            4 => Self::DroppingNoItem,
            _ => Self::Idle,
        }
    }

    #[must_use]
    pub const fn id(self) -> i32 {
        self as i32
    }
}

/// A copper golem summoned by placing a carved pumpkin or jack o'lantern on copper.
///
/// Wiki: <https://minecraft.wiki/w/Copper_Golem>
pub struct CopperGolemEntity {
    pub mob_entity: MobEntity,
    pub weather_state: AtomicI32,
    pub state: AtomicI32,
    pub next_weathering_tick: AtomicI64,
    last_lightning: sculith_util::atomic_cell::AtomicCell<Option<uuid::Uuid>>,
    last_bedrock_properties: AtomicI32,
}

impl CopperGolemEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let golem = Self {
            mob_entity,
            weather_state: AtomicI32::new(WeatherState::Unaffected.id()),
            state: AtomicI32::new(CopperGolemState::Idle.id()),
            next_weathering_tick: AtomicI64::new(antenna::RESET),
            last_lightning: sculith_util::atomic_cell::AtomicCell::new(None),
            last_bedrock_properties: AtomicI32::new(0),
        };
        let mob_arc = Arc::new(golem);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(1, Box::new(sorting::SortItems::default()));
            goal_selector.add_goal(2, Box::new(WanderAroundGoal::new(1.0)));
            goal_selector.add_goal(
                3,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 6.0),
            );
            goal_selector.add_goal(4, Box::new(RandomLookAroundGoal::default()));
        };

        mob_arc
    }

    #[must_use]
    pub fn get_weather_state(&self) -> WeatherState {
        WeatherState::from_id(self.weather_state.load(Ordering::Relaxed))
    }

    pub fn set_weather_state(&self, state: WeatherState) {
        self.weather_state.store(state.id(), Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            sculith_data::tracked_data::copper_golem::WEATHER_STATE,
            VarInt(state.id()),
        );
    }

    #[must_use]
    pub fn get_state(&self) -> CopperGolemState {
        CopperGolemState::from_id(self.state.load(Ordering::Relaxed))
    }

    pub fn set_state(&self, state: CopperGolemState) {
        self.state.store(state.id(), Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            sculith_data::tracked_data::copper_golem::COPPER_GOLEM_STATE,
            VarInt(state.id()),
        );
    }

    #[must_use]
    pub fn step_sound(&self) -> Sound {
        match self.get_weather_state() {
            WeatherState::Unaffected | WeatherState::Exposed => Sound::EntityCopperGolemStep,
            WeatherState::Weathered => Sound::EntityCopperGolemWeatheredStep,
            WeatherState::Oxidized => Sound::EntityCopperGolemOxidizedStep,
        }
    }

    #[must_use]
    pub fn ready_for_shearing(&self) -> bool {
        self.flower().is_some()
    }

    pub fn shear(&self, category: SoundCategory) {
        self.try_shear(category);
    }
}

impl CustomSound for CopperGolemEntity {
    fn hurt_sound(&self) -> Option<Sound> {
        Some(match self.get_weather_state() {
            WeatherState::Unaffected | WeatherState::Exposed => Sound::EntityCopperGolemHurt,
            WeatherState::Weathered => Sound::EntityCopperGolemWeatheredHurt,
            WeatherState::Oxidized => Sound::EntityCopperGolemOxidizedHurt,
        })
    }

    fn death_sound(&self) -> Option<Sound> {
        Some(match self.get_weather_state() {
            WeatherState::Unaffected | WeatherState::Exposed => Sound::EntityCopperGolemDeath,
            WeatherState::Weathered => Sound::EntityCopperGolemWeatheredDeath,
            WeatherState::Oxidized => Sound::EntityCopperGolemOxidizedDeath,
        })
    }
}

impl Mob for CopperGolemEntity {
    fn on_removed(&self) {
        self.mob_entity
            .goals_selector
            .remove_goal::<sorting::SortItems>(self);
    }

    fn mob_play_step_sound(&self, _pos: &BlockPos, _state: &BlockState) {
        self.play_entity_sound(self.step_sound(), 1.0, 1.0);
    }

    fn as_custom_sound(&self) -> Option<&dyn crate::entity::custom_sound::CustomSound> {
        Some(self)
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_long(
            "next_weather_age",
            self.next_weathering_tick.load(Ordering::Relaxed),
        );
        nbt.put_int("weather_state", self.get_weather_state().id());
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        if let Some(next) = nbt.get_long("next_weather_age") {
            self.next_weathering_tick.store(
                if next < antenna::WAXED {
                    antenna::RESET
                } else {
                    next
                },
                Ordering::Relaxed,
            );
        }
        if let Some(state) = nbt.get_int("weather_state") {
            self.set_weather_state(WeatherState::from_id(state));
        }
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn mob_on_lightning_strike(
        &self,
        caller: &dyn EntityBase,
        lightning: &crate::entity::lightning::LightningBoltEntity,
    ) {
        self.mob_entity
            .living_entity
            .on_lightning_strike(caller, lightning);
        let bolt = Some(lightning.get_entity().entity_uuid);
        if self.last_lightning.swap(bolt) != bolt {
            let stage = self.get_weather_state();
            if stage != WeatherState::Unaffected {
                self.next_weathering_tick
                    .store(antenna::RESET, Ordering::Release);
                self.set_weather_state(stage.previous());
            }
        }
    }

    fn mob_bedrock_spawn_properties(&self) -> PropertySyncData {
        PropertySyncData {
            int_entries_list: [
                (0, self.get_state().id()),
                (1, i32::from(self.ready_for_shearing())),
                (2, self.get_weather_state().id()),
            ]
            .into(),
            ..PropertySyncData::default()
        }
    }

    fn post_tick(&self) {
        self.age_copper();
        if self.get_entity().is_removed() {
            return;
        }
        // Equipment transfers can change the flower independently of the AI goal.
        // Read it after the inventory locks have been released.
        let properties = self.get_state().id()
            | (i32::from(self.ready_for_shearing()) << 3)
            | (self.get_weather_state().id() << 4);
        if self
            .last_bedrock_properties
            .swap(properties, Ordering::Relaxed)
            != properties
            && !self.get_entity().is_removed()
        {
            super::bedrock_variants::send_update(self);
        }
    }

    fn mob_init_data_tracker(&self) {
        let entity = self.get_entity();
        entity.set_synced_data(
            sculith_data::tracked_data::copper_golem::WEATHER_STATE,
            VarInt(self.get_weather_state().id()),
        );
        entity.set_synced_data(
            sculith_data::tracked_data::copper_golem::COPPER_GOLEM_STATE,
            VarInt(self.get_state().id()),
        );
    }

    fn mob_interact(&self, player: &Arc<Player>, stack: &mut ItemStack) -> bool {
        self.use_item(player, stack, None)
    }

    fn mob_interact_with_hand(
        &self,
        player: &Arc<Player>,
        stack: &mut ItemStack,
        hand: sculith_util::Hand,
    ) -> Option<bool> {
        let handled = self.use_item(player, stack, Some(hand));
        // Both packet handlers write this value back. A plugin may have changed
        // the hand or selected hotbar slot, including while refusing an action.
        *stack = player.inventory.get_stack_in_hand(hand);
        Some(handled)
    }
}

#[cfg(test)]
mod wire;
