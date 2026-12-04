use std::sync::Arc;

use sculith_data::sound::Sound;
use sculith_nbt::compound::NbtCompound;

use crate::entity::{
    Entity, EntityBase,
    custom_sound::CustomSound,
    mob::{Mob, MobEntity, slime::SlimeEntity},
};

pub struct MagmaCubeEntity {
    pub slime: Arc<SlimeEntity>,
}

impl MagmaCubeEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        Arc::new(Self {
            slime: SlimeEntity::new(entity),
        })
    }
}

impl CustomSound for MagmaCubeEntity {
    fn death_sound(&self) -> Option<Sound> {
        let size = self.slime.get_size();
        Some(if size == 1 {
            Sound::EntityMagmaCubeDeathSmall
        } else {
            Sound::EntityMagmaCubeDeath
        })
    }
    fn hurt_sound(&self) -> Option<Sound> {
        let size = self.slime.get_size();
        Some(if size == 1 {
            Sound::EntityMagmaCubeHurtSmall
        } else {
            Sound::EntityMagmaCubeHurt
        })
    }
}

impl Mob for MagmaCubeEntity {
    fn xp_reward(&self) -> u32 {
        self.slime.xp_reward()
    }

    fn get_mob_entity(&self) -> &MobEntity {
        self.slime.get_mob_entity()
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        self.slime.mob_write_nbt(nbt);
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        self.slime.mob_read_nbt(nbt);
    }

    fn mob_passenger_attachment_point(
        &self,
        passenger: &dyn crate::entity::EntityBase,
        index: usize,
    ) -> Option<sculith_util::math::vector3::Vector3<f64>> {
        self.slime.mob_passenger_attachment_point(passenger, index)
    }

    fn mob_metadata(&self) -> Option<crate::entity::mob::MobMetadata> {
        self.slime.mob_metadata()
    }

    fn mob_tick(&self, caller: &dyn EntityBase) {
        self.slime.mob_tick(caller);
    }

    fn post_tick(&self) {
        self.slime.post_tick();
    }

    fn mob_receives_player_touch(&self) -> bool {
        true
    }

    fn mob_player_collision(&self, player: &Arc<crate::entity::player::Player>) {
        self.slime.deal_damage(player);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering::Relaxed;

    use sculith_data::{attributes::Attributes, entity::EntityType};
    use sculith_util::math::vector3::Vector3;

    use crate::entity::ai::test_support::world;

    use super::*;

    #[tokio::test]
    async fn magma_cube_size_survives_save_and_split() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let create = || {
            MagmaCubeEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.0, 64.0, 0.0),
                &EntityType::MAGMA_CUBE,
            ))
        };
        let original = create();
        original.slime.set_size(4, true);
        let mut nbt = NbtCompound::new();
        original.mob_write_nbt(&mut nbt);
        assert_eq!(nbt.get_int("Size"), Some(3));

        let loaded = create();
        loaded.slime.set_size(1, true);
        loaded.mob_read_nbt(&NbtCompound::new());
        assert_eq!(loaded.slime.get_size(), 1);
        loaded.mob_read_nbt(&nbt);
        assert_eq!(loaded.slime.get_size(), 4);
        assert!((loaded.get_entity().entity_dimension.load().width - 2.08).abs() < 0.001);
        let living = &loaded.get_mob_entity().living_entity;
        assert!((living.get_attribute_value(&Attributes::ATTACK_DAMAGE) - 6.0).abs() < 0.001);
        assert!((living.get_attribute_value(&Attributes::ARMOR) - 12.0).abs() < 0.001);

        living.dead.store(true, Relaxed);
        loaded.post_tick();
        let children = world.entities.load();
        assert!((2..=4).contains(&children.len()));
        for child in children.iter() {
            let child = (child.as_ref() as &dyn std::any::Any)
                .downcast_ref::<MagmaCubeEntity>()
                .ok_or("a magma cube split into a different actor implementation")?;
            assert_eq!(child.slime.get_size(), 2);
            let living = &child.get_mob_entity().living_entity;
            assert!((living.get_attribute_value(&Attributes::ATTACK_DAMAGE) - 4.0).abs() < 0.001);
            assert!((living.get_attribute_value(&Attributes::ARMOR) - 6.0).abs() < 0.001);
        }
        world.level.shutdown().await;
        Ok(())
    }
}
