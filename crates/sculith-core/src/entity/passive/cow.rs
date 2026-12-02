use std::sync::{
    Arc, LazyLock, Weak,
    atomic::{AtomicU8, Ordering},
};

use rand::RngExt;
use sculith_data::BlockState;
use sculith_data::cow_sound_variant::CowSoundVariant;
use sculith_data::cow_variant::CowVariant;
use sculith_data::data_component::DataComponent;
use sculith_data::data_component_impl::{CowSoundVariantImpl, CowVariantImpl, DataComponentImpl};
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::Sound;
use sculith_data::{entity::EntityType, item::Item};
use sculith_nbt::compound::NbtCompound;
use sculith_nbt::tag::NbtTag;
use sculith_protocol::bedrock::client::CSyncActorProperty;
use sculith_protocol::bedrock::client::set_actor_data::{
    CSetActorData, PropertySyncData, SyncedActorDataList,
};
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::codec::var_ulong::VarULong;
use sculith_util::math::position::BlockPos;

use crate::entity::{
    Entity, EntityBase,
    ageable::AgeableMob,
    ai::goal::{
        breed::BreedGoal, escape_danger::EscapeDangerGoal, follow_parent::FollowParentGoal,
        look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal, swim::SwimGoal,
        tempt::TemptGoal, wander_around::WanderAroundGoal,
    },
    custom_sound::CustomSound,
    mob::{Mob, MobEntity, spawn::SpawnGroupData},
    passive::animal::Animal,
    player::Player,
};
use crate::item::items::bucket::fill_bucket_stack;
use crate::world::World;

const SOUND_VOLUME: f32 = 0.4;
const BEDROCK_CLIMATE_VARIANT: u32 = 0;
const BEDROCK_SOUND_VARIANT: u32 = 1;

/// Represents a Cow, a common passive mob that provides milk, leather, and beef.
///
/// Wiki: <https://minecraft.wiki/w/Cow>
pub struct CowEntity {
    pub mob_entity: MobEntity,
    pub ageable_data: crate::entity::ageable::AgeableData,
    pub variant: AtomicU8,
    pub sound_variant: AtomicU8,
}

impl CowEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let cow = Self {
            mob_entity,
            ageable_data: crate::entity::ageable::AgeableData::default(),
            variant: AtomicU8::new(CowVariant::default().id()),
            sound_variant: AtomicU8::new(CowSoundVariant::Classic as u8),
        };
        let mob_arc = Arc::new(cow);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(1, EscapeDangerGoal::new(2.0));
            goal_selector.add_goal(2, BreedGoal::new(1.0));
            goal_selector.add_goal(
                3,
                Box::new(TemptGoal::with_tag(
                    1.25,
                    &sculith_data::tag::Item::MINECRAFT_COW_FOOD,
                    false,
                )),
            );
            goal_selector.add_goal(4, Box::new(FollowParentGoal::new(1.25)));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::water_avoiding(1.0)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 6.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));
        };

        mob_arc
    }

    pub fn set_variant(&self, variant: CowVariant) {
        self.set_variant_id(variant.id());
    }

    pub fn set_variant_id(&self, raw_id: u8) {
        let previous = self.variant.swap(raw_id, Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            sculith_data::tracked_data::cow::DATA_VARIANT_ID,
            VarInt(i32::from(raw_id)),
        );
        if previous != raw_id {
            self.send_bedrock_properties();
        }
    }

    fn variant_name(&self) -> String {
        let variant_id = u32::from(self.variant.load(Ordering::Relaxed));
        self.resolve_dynamic_entry_id("minecraft:cow_variant", variant_id, |id| {
            let variant = CowVariant::from_id(id as u8).unwrap_or_default();
            format!("minecraft:{}", variant.to_name())
        })
    }

    pub(crate) fn bedrock_property_definition() -> &'static CSyncActorProperty {
        static DEFINITION: LazyLock<CSyncActorProperty> = LazyLock::new(|| {
            let enum_property = |name: &str, variants: &[&str]| {
                let mut property = NbtCompound::new();
                property.put_string("name", name.to_owned());
                property.put_int("type", 3);
                property.put_list(
                    "enum",
                    variants
                        .iter()
                        .map(|&variant| NbtTag::String(variant.into()))
                        .collect(),
                );
                NbtTag::Compound(property)
            };
            let mut definition = NbtCompound::new();
            definition.put_string("type", "minecraft:cow".to_owned());
            definition.put_list(
                "properties",
                vec![
                    enum_property("minecraft:climate_variant", &["temperate", "warm", "cold"]),
                    enum_property("minecraft:sound_variant", &["default", "moody"]),
                ],
            );
            CSyncActorProperty { definition }
        });
        &DEFINITION
    }

    fn bedrock_properties(&self) -> PropertySyncData {
        // Bedrock orders the climate enum as temperate, warm, cold.
        let climate = match CowVariant::from_name(&self.variant_name()).unwrap_or_default() {
            CowVariant::Temperate => 0,
            CowVariant::Warm => 1,
            CowVariant::Cold => 2,
        };
        let sound = match self.sound_variant() {
            CowSoundVariant::Classic => 0,
            CowSoundVariant::Moody => 1,
        };
        PropertySyncData {
            int_entries_list: [
                (BEDROCK_CLIMATE_VARIANT, climate),
                (BEDROCK_SOUND_VARIANT, sound),
            ]
            .into(),
            ..PropertySyncData::default()
        }
    }

    fn send_bedrock_properties(&self) {
        let entity = self.get_entity();
        entity.world.load().send_to_tracking_players_bedrock(
            entity,
            &CSetActorData {
                target_runtime_id: VarULong(entity.entity_id as u64),
                actor_data: SyncedActorDataList::default(),
                synced_properties: self.bedrock_properties(),
                tick: VarULong(0),
            },
        );
    }

    fn sound_variant(&self) -> CowSoundVariant {
        CowSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed)).unwrap_or_default()
    }

    pub fn set_sound_variant(&self, sound_variant: CowSoundVariant) {
        let previous = self
            .sound_variant
            .swap(sound_variant.id(), Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            sculith_data::tracked_data::cow::DATA_SOUND_VARIANT_ID,
            VarInt(sound_variant as u8 as i32),
        );
        if previous != sound_variant.id() {
            self.send_bedrock_properties();
        }
    }
}

impl CustomSound for CowEntity {
    fn death_sound(&self) -> Option<Sound> {
        Some(self.sound_variant().death_sound(self.is_baby()))
    }

    fn hurt_sound(&self) -> Option<Sound> {
        Some(self.sound_variant().hurt_sound(self.is_baby()))
    }

    fn sound_volume(&self) -> f32 {
        SOUND_VOLUME
    }
}

impl AgeableMob for CowEntity {
    fn get_ageable_data(&self) -> &crate::entity::ageable::AgeableData {
        &self.ageable_data
    }
}

impl Animal for CowEntity {
    fn is_food(&self, item_stack: &ItemStack) -> bool {
        use sculith_data::tag::Taggable;
        item_stack
            .item
            .has_tag(&sculith_data::tag::Item::MINECRAFT_COW_FOOD)
    }

    fn get_breed_offspring(&self, partner: &dyn EntityBase) -> Arc<dyn EntityBase> {
        let entity = self.get_entity();
        let baby = Self::new(Entity::new(
            entity.world.load_full(),
            entity.pos.load(),
            &EntityType::COW,
        ));
        if let Some(partner) = partner.cast_any().downcast_ref::<Self>() {
            let parent = if self.get_random().random::<bool>() {
                self
            } else {
                partner
            };
            baby.variant
                .store(parent.variant.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        baby
    }
}

impl Mob for CowEntity {
    fn mob_play_step_sound(&self, _pos: &BlockPos, _state: &BlockState) {
        self.play_entity_sound(self.sound_variant().step_sound(self.is_baby()), 0.15, 1.0);
    }

    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(self.sound_variant().ambient_sound(self.is_baby()))
    }

    fn mob_get_component(&self, component: DataComponent) -> Option<Box<dyn DataComponentImpl>> {
        match component {
            DataComponent::CowVariant => Some(Box::new(CowVariantImpl {
                value: self.variant_name().into(),
            })),
            DataComponent::CowSoundVariant => Some(Box::new(CowSoundVariantImpl {
                value: format!("minecraft:{}", self.sound_variant().to_name()).into(),
            })),
            _ => None,
        }
    }

    fn finalize_spawn(
        &self,
        world: &Arc<World>,
        _reason: crate::entity::mob::spawn::EntitySpawnReason,
        group_data: Option<SpawnGroupData>,
    ) -> Option<SpawnGroupData> {
        let biome = world.get_biome(&self.get_entity().block_pos.load());
        self.set_variant(CowVariant::select_for_biome(biome.registry_id));
        let sound_variants = CowSoundVariant::ALL;
        self.set_sound_variant(
            sound_variants[self.get_random().random_range(0..sound_variants.len())],
        );
        self.finalize_spawn_super(group_data)
    }

    fn has_audited_tick(&self) -> bool {
        true
    }

    fn as_ageable(&self) -> Option<&dyn AgeableMob> {
        Some(self)
    }

    fn as_custom_sound(&self) -> Option<&dyn CustomSound> {
        Some(self)
    }

    fn as_animal(&self) -> Option<&dyn Animal> {
        Some(self)
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn mob_init_data_tracker(&self) {
        let entity = self.get_entity();
        let is_baby = self.is_baby();
        if is_baby {
            entity.set_synced_data(sculith_data::tracked_data::cow::DATA_BABY_ID, true);
        }
        entity.set_synced_data(
            sculith_data::tracked_data::cow::DATA_VARIANT_ID,
            VarInt(self.variant.load(Ordering::Relaxed) as i32),
        );
        entity.set_synced_data(
            sculith_data::tracked_data::cow::DATA_SOUND_VARIANT_ID,
            VarInt(self.sound_variant.load(Ordering::Relaxed) as i32),
        );
    }

    fn mob_bedrock_spawn_properties(&self) -> PropertySyncData {
        self.bedrock_properties()
    }

    fn mob_set_variant_name(&self, name: &str) {
        if let Some(id) = self.resolve_dynamic_raw_id("minecraft:cow_variant", name, |n| {
            CowVariant::from_name(n).map(|v| u32::from(v.id()))
        }) && let Ok(variant_id) = u8::try_from(id)
        {
            self.set_variant_id(variant_id);
        }
    }

    fn mob_set_sound_variant_name(&self, name: &str) {
        if let Some(v) = CowSoundVariant::from_name(name) {
            self.set_sound_variant(v);
        }
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_string("variant", self.variant_name());
        nbt.put_string(
            "sound_variant",
            format!("minecraft:{}", self.sound_variant().to_name()),
        );
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        if let Some(variant_str) = nbt.get_string("variant")
            && let Some(id) =
                self.resolve_dynamic_raw_id("minecraft:cow_variant", variant_str, |n| {
                    CowVariant::from_name(n).map(|v| u32::from(v.id()))
                })
            && let Ok(variant_id) = u8::try_from(id)
        {
            self.variant.store(variant_id, Ordering::Relaxed);
        }
        if let Some(sound_str) = nbt.get_string("sound_variant")
            && let Some(sound_variant) = CowSoundVariant::from_name(sound_str)
        {
            self.sound_variant
                .store(sound_variant as u8, Ordering::Relaxed);
        }
    }

    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        if item_stack.get_item() == &Item::BUCKET && !self.is_baby() {
            self.get_entity().world.load().play_sound_expect(
                player,
                Sound::EntityCowMilk,
                sculith_data::sound::SoundCategory::Players,
                &player.position(),
            );
            fill_bucket_stack(item_stack, player, &Item::MILK_BUCKET);
            return true;
        }
        self.animal_interact(player, item_stack)
    }
}

#[cfg(test)]
mod tests {
    use super::{CSyncActorProperty, CowEntity, CowSoundVariant, CowVariant, Entity, EntityType};
    use crate::entity::{ai::test_support::world, bedrock_actor_spawn_packet};
    use sculith_nbt::tag::NbtTag;
    use sculith_protocol::serial::{PacketRead, PacketWrite};
    use sculith_util::math::vector3::Vector3;

    #[test]
    fn bedrock_cow_definition_matches_native_property_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut encoded = Vec::new();
        CowEntity::bedrock_property_definition().write(&mut encoded)?;
        assert!(encoded.starts_with(&[10, 0]));
        let mut body = encoded.as_slice();
        let definition = CSyncActorProperty::read(&mut body)?.definition;
        assert!(body.is_empty());
        assert_eq!(definition.get_string("type"), Some("minecraft:cow"));
        let properties = definition
            .get_list("properties")
            .ok_or("missing property list")?;
        let expected: [(&str, &[&str]); 2] = [
            ("minecraft:climate_variant", &["temperate", "warm", "cold"]),
            ("minecraft:sound_variant", &["default", "moody"]),
        ];
        assert_eq!(properties.len(), expected.len());
        for (property, (name, variants)) in properties.iter().zip(expected) {
            let property = property.extract_compound().ok_or("invalid property tag")?;
            assert_eq!(property.get_string("name"), Some(name));
            assert_eq!(property.get_int("type"), Some(3));
            let enums = property.get_list("enum").ok_or("missing property enum")?;
            let values: Option<Vec<_>> = enums.iter().map(NbtTag::extract_string).collect();
            assert_eq!(values.as_deref(), Some(variants));
        }
        Ok(())
    }

    #[tokio::test]
    async fn bedrock_cow_spawn_writes_climate_property() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let cow = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        for (variant, sound, climate_value, sound_value) in [
            (CowVariant::Temperate, CowSoundVariant::Classic, 0, 0),
            (CowVariant::Warm, CowSoundVariant::Moody, 2, 2),
            (CowVariant::Cold, CowSoundVariant::Classic, 4, 0),
        ] {
            cow.set_variant(variant);
            cow.set_sound_variant(sound);
            let packet = bedrock_actor_spawn_packet(cow.as_ref(), true);
            assert_eq!(packet.actor_type, "minecraft:cow");
            let mut property_bytes = Vec::new();
            packet.synced_properties.write(&mut property_bytes)?;
            assert!(
                property_bytes == [2, 0, climate_value, 1, sound_value, 0]
                    || property_bytes == [2, 1, sound_value, 0, climate_value, 0],
                "{property_bytes:?}"
            );
        }
        world.level.shutdown().await;
        Ok(())
    }
}
