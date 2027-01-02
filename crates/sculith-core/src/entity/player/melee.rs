//! Attack timing and potion rules shared by both player protocols.
use std::sync::atomic::Ordering;

use sculith_data::{
    attributes::Attributes,
    data_component_impl::{AttributeModifiersImpl, MinimumAttackChargeImpl, Operation},
    effect::StatusEffect,
    item::Item,
    item_stack::ItemStack,
};

use super::Player;

impl Player {
    pub(super) fn tick_attack_charge(&self, full_vanilla: bool) {
        if full_vanilla {
            // Sample the final selection once per tick. Durability changes, or
            // switching slots between two copies of the same item, keep charge.
            let held = {
                let inventory = self
                    .inventory
                    .main_inventory
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let stack = &inventory[usize::from(self.inventory.get_selected_slot())];
                if stack.is_empty() {
                    Item::AIR.id
                } else {
                    stack.item.id
                }
            };
            if self.last_attack_item.swap(held, Ordering::Relaxed) != held {
                self.last_attacked_ticks.store(0, Ordering::Relaxed);
                return;
            }
        }
        self.last_attacked_ticks.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn melee_charge(
        &self,
        stack: &ItemStack,
        full_vanilla: bool,
        tps: f64,
    ) -> Option<f64> {
        let minimum = stack
            .get_data_component::<MinimumAttackChargeImpl>()
            .map_or(0.0, |charge| charge.charge);
        let speed = if full_vanilla {
            self.living_entity
                .get_attribute_value(&Attributes::ATTACK_SPEED)
        } else if self.client.java().is_some() && minimum > 0.0 {
            // Outside the full pack only Java weapons with a minimum charge wait.
            let added = stack
                .get_data_component::<AttributeModifiersImpl>()
                .and_then(|modifiers| {
                    modifiers.attribute_modifiers.iter().rfind(|modifier| {
                        modifier.operation == Operation::AddValue
                            && modifier.id == "minecraft:base_attack_speed"
                    })
                })
                .map_or(0.0, |modifier| modifier.amount);
            if stack.is_empty() {
                4.0 - 2.4
            } else {
                4.0 + added
            }
        } else {
            return Some(1.0);
        };
        if minimum > 0.0 && (self.get_attack_cooldown_progress(tps, 5.0, speed) as f32) < minimum {
            return None;
        }
        Some(self.get_attack_cooldown_progress(tps, 0.5, speed))
    }

    pub(crate) fn apply_melee_potion_effects(&self, mut damage: f64) -> f64 {
        if self.living_entity.entity.world.load().full_vanilla {
            // The attack attribute already includes these effects, also for spears.
            return damage.max(0.0);
        }
        let effects = self
            .living_entity
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Bedrock applies Strength before Weakness, regardless of effect arrival order.
        if let Some(strength) = effects.get(&StatusEffect::STRENGTH) {
            for _ in 0..=strength.amplifier {
                damage = damage.mul_add(1.3, 1.0);
            }
        }
        if let Some(weakness) = effects.get(&StatusEffect::WEAKNESS) {
            for _ in 0..=weakness.amplifier {
                damage = damage.mul_add(0.8, -0.5);
            }
        }
        damage.max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;

    use sculith_data::{
        Enchantment, attributes::Attributes, data_component_impl::EquipmentSlot,
        effect::StatusEffect, entity::EntityType, item::Item, item_stack::ItemStack,
        potion::Potion,
    };
    use sculith_nbt::compound::NbtCompound;
    use sculith_util::math::vector3::Vector3;
    use uuid::Uuid;

    use super::Player;
    use crate::{
        entity::{EntityBase, r#type::from_type},
        net::bedrock::mixed_content_session,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn equip(player: &Player, stack: &ItemStack) {
        player.inventory.set_held_item(stack.clone());
        player
            .living_entity
            .apply_and_send_equipment_attribute_modifiers(&[(
                EquipmentSlot::MAIN_HAND,
                stack.clone(),
            )]);
    }

    fn hit(player: &Player) -> Result<f32, Box<dyn std::error::Error>> {
        let target = from_type(
            &EntityType::IRON_GOLEM,
            Vector3::new(0.5, 100.0, 2.5),
            &player.world(),
            Uuid::new_v4(),
        );
        let hp = &target.get_living_entity().ok_or("missing golem")?.health;
        let before = hp.load();
        player.attack(&target);
        Ok(before - hp.load())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn both_editions_share_charge_and_only_the_weapon_part_crits() -> TestResult {
        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let (server, world, players, client) = mixed_content_session(&folder, "all").await;
        assert!(world.full_vanilla);
        let mut sword = ItemStack::new(1, &Item::DIAMOND_SWORD);
        sword.enchant(&Enchantment::SHARPNESS, 5);
        for player in &players {
            let living = &player.living_entity;
            let entity = player.get_entity();
            entity.set_pos(Vector3::new(0.5, 100.0, 0.5));
            entity.on_ground.store(false, Relaxed);
            equip(player, &sword);
            player.tick_attack_charge(true);
            assert_eq!(player.last_attacked_ticks.load(Relaxed), 0);
            for _ in 0..12 {
                player.tick_attack_charge(true);
            }
            living.fall_distance.store(1.0);
            assert!((hit(player)? - 13.5).abs() < 0.001);
            assert_eq!(player.last_attacked_ticks.load(Relaxed), 0);
            living.fall_distance.store(0.0);
            for _ in 0..2 {
                player.tick_attack_charge(true);
            }
            // At 20% charge the sword and Sharpness scale differently.
            let expected = 7.0 * (0.2 + 0.8 * 0.2 * 0.2) + 3.0 * 0.2;
            assert!((hit(player)? - expected).abs() < 0.001);
            player.tick_attack_charge(true);
            equip(player, &ItemStack::new(1, &Item::DIAMOND_SWORD));
            player.tick_attack_charge(true);
            assert_eq!(player.last_attacked_ticks.load(Relaxed), 2);
            equip(player, &ItemStack::new(1, &Item::DIAMOND_AXE));
            player.tick_attack_charge(true);
            assert_eq!(player.last_attacked_ticks.load(Relaxed), 0);
            assert_eq!(living.get_attribute_value(&Attributes::ATTACK_DAMAGE), 9.0);
        }
        world.players.store(Arc::default());
        players[1].client.java().ok_or("missing Java")?.close();
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saved_strength_and_weakness_apply_once_and_follow_the_pack_selection() -> TestResult {
        for modules in ["all", "none", "pigs"] {
            let folder = tempfile::tempdir()?;
            crate::content::install_for_test(&folder)?;
            let (server, world, players, client) = mixed_content_session(&folder, modules).await;
            let full = modules == "all";
            assert_eq!(world.full_vanilla, full);
            for player in &players {
                let living = &player.living_entity;
                let damage = || living.get_attribute_value(&Attributes::ATTACK_DAMAGE);
                assert_eq!(damage(), 1.0);
                living.add_effect(Potion::STRONG_STRENGTH.effects[0].clone());
                living.add_effect(Potion::WEAKNESS.effects[0].clone());
                assert_eq!(damage(), if full { 3.0 } else { 1.0 });
                let mut saved = NbtCompound::new();
                living.write_living_nbt(&mut saved);
                assert!(living.remove_effect(&StatusEffect::WEAKNESS));
                assert!(living.remove_effect(&StatusEffect::STRENGTH));
                for _ in 0..2 {
                    living.read_living_nbt_non_mut(&saved);
                    assert_eq!(damage(), if full { 3.0 } else { 1.0 });
                }
                assert!(living.remove_effect(&StatusEffect::WEAKNESS));
                assert_eq!(damage(), if full { 7.0 } else { 1.0 });
                assert!(living.remove_effect(&StatusEffect::STRENGTH));
                assert_eq!(damage(), 1.0);
                let sword = ItemStack::new(1, &Item::DIAMOND_SWORD);
                equip(player, &sword);
                assert_eq!(damage(), if full { 7.0 } else { 8.0 });
                player.last_attacked_ticks.store(0, Relaxed);
                if !full {
                    assert_eq!(player.melee_charge(&sword, false, 20.0), Some(1.0));
                }
            }
            world.players.store(Arc::default());
            players[1].client.java().ok_or("missing Java")?.close();
            client.close().await;
            server.shutdown().await;
        }
        Ok(())
    }
}
