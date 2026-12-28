use super::*;

#[test]
fn only_a_loaded_full_pack_enables_vanilla_defaults() -> io::Result<()> {
    let folder = tempfile::tempdir()?;
    assert!(!Content::load(folder.path(), "auto")?.full_vanilla);
    assert!(!Content::load(folder.path(), "none")?.full_vanilla);
    assert!(!Content::parse(DISTRIBUTION, "pigs,cows")?.full_vanilla);
    assert!(Content::parse(DISTRIBUTION, "auto")?.full_vanilla);
    assert!(Content::parse(DISTRIBUTION, "all")?.full_vanilla);
    Ok(())
}

#[test]
fn shipped_pack_covers_every_registered_entity_and_item() -> io::Result<()> {
    let all = Content::parse(DISTRIBUTION, "all")?;
    for kind in EntityType::ALL {
        assert!(all.entity(kind), "{}", kind.resource_name);
    }
    assert_eq!(all.entities.count(), EntityType::ALL.len());
    let mut count = 0;
    for item in (0..=u16::MAX).filter_map(Item::from_id) {
        count += 1;
        assert!(all.item(item), "{}", item.registry_key);
    }
    assert_eq!(all.items.count(), count);
    assert!(all.villager_trading && all.snowball_knockback);
    Ok(())
}

#[test]
fn mob_modules_pair_every_egg_with_its_actor_and_toolkit() -> io::Result<()> {
    let mut eggs = 0;
    for egg in (0..=u16::MAX).filter_map(Item::from_id) {
        let key = egg
            .registry_key
            .strip_prefix("minecraft:")
            .unwrap_or(egg.registry_key);
        let Some(name) = key.strip_suffix("_spawn_egg") else {
            continue;
        };
        let actor = EntityType::from_name(name).ok_or_else(|| io::Error::other(name))?;
        let active = Content::parse(DISTRIBUTION, &format!("mob_{name}"))?;
        assert!(active.entity(actor) && active.item(egg), "{name}");
        eggs += 1;
    }
    assert_eq!(eggs, 89);
    let sheep = Content::parse(DISTRIBUTION, "mob_sheep")?;
    for item in [
        &Item::WHEAT,
        &Item::SHEARS,
        &Item::MUTTON,
        &Item::COOKED_MUTTON,
        &Item::MAGENTA_DYE,
        &Item::MAGENTA_WOOL,
    ] {
        assert!(sheep.item(item), "{}", item.registry_key);
    }
    assert!(!sheep.entity(&EntityType::COW));
    assert!(!sheep.item(&Item::MILK_BUCKET));
    let one = Content::parse(DISTRIBUTION, "mob_goat")?;
    for item in [
        &Item::WHEAT,
        &Item::GOAT_HORN,
        &Item::BUCKET,
        &Item::MILK_BUCKET,
    ] {
        assert!(one.item(item), "{}", item.registry_key);
    }
    assert!(!one.entity(&EntityType::SHEEP));
    let guardian = Content::parse(DISTRIBUTION, "guardians")?;
    for kind in [&EntityType::GUARDIAN, &EntityType::ELDER_GUARDIAN] {
        assert!(guardian.entity(kind));
    }
    for item in [&Item::COD, &Item::PRISMARINE_SHARD, &Item::WET_SPONGE] {
        assert!(guardian.item(item), "{}", item.registry_key);
    }
    assert!(!guardian.entity(&EntityType::BREEZE));
    let breeze = Content::parse(DISTRIBUTION, "mob_breeze")?;
    assert!(breeze.entity(&EntityType::BREEZE_WIND_CHARGE));
    assert!(breeze.entity(&EntityType::WIND_CHARGE));
    assert!(breeze.item(&Item::BREEZE_ROD) && breeze.item(&Item::WIND_CHARGE));
    assert!(!breeze.entity(&EntityType::GUARDIAN));
    let simple = Content::parse(DISTRIBUTION, "entity.breeze")?;
    assert!(!simple.entity(&EntityType::BREEZE_WIND_CHARGE));
    assert!(!simple.item(&Item::BREEZE_SPAWN_EGG));
    Ok(())
}

#[test]
fn gameplay_modules_supply_inputs_products_and_projectiles() -> io::Result<()> {
    let herd = Content::parse(DISTRIBUTION, "livestock")?;
    for item in [
        &Item::WHEAT_SEEDS,
        &Item::GOLDEN_DANDELION,
        &Item::CARROT_ON_A_STICK,
        &Item::MILK_BUCKET,
        &Item::BROWN_EGG,
        &Item::BLUE_EGG,
        &Item::COOKED_CHICKEN,
    ] {
        assert!(herd.item(item), "{}", item.registry_key);
    }
    for kind in [
        &EntityType::EGG,
        &EntityType::CHICKEN,
        &EntityType::PIG,
        &EntityType::COW,
        &EntityType::SHEEP,
        &EntityType::GOAT,
    ] {
        assert!(herd.entity(kind));
    }
    assert!(!herd.item(&Item::BREEZE_ROD));
    assert!(!herd.villager_trading);
    let crops = Content::parse(DISTRIBUTION, "farming")?;
    for item in [
        &Item::BONE_MEAL,
        &Item::SUGAR_CANE,
        &Item::WATER_BUCKET,
        &Item::WHEAT_SEEDS,
        &Item::IRON_HOE,
        &Item::DISPENSER,
        &Item::BLUE_ORCHID,
    ] {
        assert!(crops.item(item), "{}", item.registry_key);
    }
    assert!(!crops.entity(&EntityType::PIG));
    let ice = Content::parse(DISTRIBUTION, "winter")?;
    assert!(ice.entity(&EntityType::FROSTBITE) && ice.entity(&EntityType::ICE_BALL));
    for item in (0..=u16::MAX)
        .filter_map(Item::from_id)
        .filter(|it| it.id >= Item::BRITTLE_ICE.id)
    {
        assert!(ice.item(item), "{}", item.registry_key);
    }
    assert!(ice.item(&Item::CALCITE) && ice.item(&Item::STONECUTTER));
    assert!(!ice.entity(&EntityType::VILLAGER));
    Ok(())
}

#[test]
fn absent_none_auto_and_required_pack_survive_restart() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let packs = root.path().join("packs");
    let base = Content::load(&packs, "auto")?;
    assert!(base.item(&Item::BOW) && base.item(&Item::SHIELD));
    assert!(base.entity(&EntityType::ZOMBIE) && base.entity(&EntityType::ARROW));
    assert!(base.item(&Item::ARROW));
    assert!(!base.entity(&EntityType::PIG) && !base.entity(&EntityType::COW));
    assert!(!base.entity(&EntityType::MAGMA_CUBE) && !base.entity(&EntityType::VILLAGER));
    assert!(!base.item(&Item::TRIDENT) && !base.villager_trading);
    assert!(Content::load(&packs, "all").is_err());
    assert!(Content::load(&packs, "magma_cube").is_err());
    install_for_test(&root)?;
    assert!(Content::load(&packs, "auto")?.villager_trading);
    assert!(!Content::load(&packs, "none")?.entity(&EntityType::VILLAGER));
    std::fs::remove_file(packs.join(FILE))?;
    assert_eq!(Content::load(&packs, "auto")?.to_string(), base.to_string());
    Ok(())
}

#[test]
fn livestock_modules_select_animals_eggs_and_drops_independently() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    install_for_test(&root)?;
    let packs = root.path().join("packs");
    for (mode, pigs, cows) in [
        ("none", false, false),
        ("magma_cube", false, false),
        ("pigs", true, false),
        ("cows", false, true),
        ("cows,pigs", true, true),
        ("auto", true, true),
        ("all", true, true),
    ] {
        let content = Content::load(&packs, mode)?;
        assert_eq!(content.entity(&EntityType::PIG), pigs, "{mode}");
        assert_eq!(content.entity(&EntityType::COW), cows, "{mode}");
        for item in [
            &Item::PIG_SPAWN_EGG,
            &Item::PORKCHOP,
            &Item::COOKED_PORKCHOP,
        ] {
            assert_eq!(content.item(item), pigs, "{mode} {}", item.registry_key);
        }
        for item in [
            &Item::COW_SPAWN_EGG,
            &Item::BEEF,
            &Item::COOKED_BEEF,
            &Item::LEATHER,
        ] {
            assert_eq!(content.item(item), cows, "{mode} {}", item.registry_key);
        }
        assert!(content.entity(&EntityType::ARROW) && content.item(&Item::ARROW));
    }
    let single = Content::parse(DISTRIBUTION, "entity.pig,item.leather")?;
    assert!(single.entity(&EntityType::PIG) && single.item(&Item::LEATHER));
    assert!(!single.entity(&EntityType::COW) && !single.item(&Item::PIG_SPAWN_EGG));
    Ok(())
}

#[test]
fn individual_content_and_transitive_modules_do_not_leak() -> io::Result<()> {
    let cube = Content::parse(DISTRIBUTION, "magma_cube")?;
    assert!(cube.entity(&EntityType::MAGMA_CUBE));
    assert!(cube.item(&Item::MAGMA_CUBE_SPAWN_EGG));
    assert!(!cube.entity(&EntityType::SLIME));
    assert!(!cube.entity(&EntityType::VILLAGER));
    assert!(!cube.villager_trading);
    let people = Content::parse(DISTRIBUTION, "villagers")?;
    assert!(people.entity(&EntityType::VILLAGER));
    assert!(!people.villager_trading);
    let trade = Content::parse(DISTRIBUTION, "villager_trading")?;
    assert!(trade.entity(&EntityType::VILLAGER) && trade.villager_trading);
    assert!(trade.item(&Item::WHEAT) && trade.item(&Item::EMERALD));
    assert!(!trade.entity(&EntityType::WANDERING_TRADER));
    assert!(!trade.entity(&EntityType::MAGMA_CUBE));
    let mix = Content::parse(
        DISTRIBUTION,
        "magma_cube, wandering_trader, entity.fox, item.diamond",
    )?;
    assert!(mix.entity(&EntityType::MAGMA_CUBE));
    assert!(mix.entity(&EntityType::FOX) && mix.item(&Item::DIAMOND));
    assert!(mix.entity(&EntityType::VILLAGER) && mix.villager_trading);
    assert!(mix.entity(&EntityType::WANDERING_TRADER));
    assert!(!mix.snowball_knockback);
    Ok(())
}

#[test]
fn malformed_packs_and_incomplete_selections_fail_closed() {
    for selector in [
        "",
        "magma_cub",
        "all,none",
        "spiders,",
        "spiders,spiders",
        "item.unknown",
        "entity.unknown",
    ] {
        assert!(
            Content::parse(DISTRIBUTION, selector).is_err(),
            "{selector}"
        );
    }
    for modules in [
        r#"[{"id":"a","requires":["b"]},{"id":"b","requires":["a"]}]"#,
        r#"[{"id":"missing","requires":["b"]}]"#,
        r#"[{"id":"a"},{"id":"a"}]"#,
        r#"[{"id":"all"}]"#,
        r#"[{"id":"bad","items":["trident"]}]"#,
        r#"[{"id":"bad","features":["telepathy"]}]"#,
        r#"[{"id":"bad","features":["villager_trading"]}]"#,
    ] {
        let file = format!(
            r#"SCULITH-PACK/1
{{"id":"sculith-vanilla","registry":"26.3","entities":[],"items":[],"modules":{modules}}}"#
        );
        assert!(
            Content::parse(file.as_bytes(), "auto").is_err(),
            "{modules}"
        );
    }
    assert!(Content::parse(b"{}", "auto").is_err());
    assert!(Content::parse(&vec![0; MAX_BYTES as usize + 1], "all").is_err());
}

#[test]
fn an_inactive_passenger_parks_the_vehicle_without_dropping_its_data() -> io::Result<()> {
    use sculith_nbt::tag::NbtTag;
    let mut cart = NbtCompound::new();
    cart.put_string("id", "minecraft:pig".into());
    let mut rider = NbtCompound::new();
    rider.put_string("id", "minecraft:magma_cube".into());
    rider.put_int("Size", 3);
    cart.put_list("Passengers", vec![NbtTag::Compound(rider)]);
    let mut dropped = NbtCompound::new();
    dropped.put_string("id", "minecraft:item".into());
    let mut item = NbtCompound::new();
    item.put_string("id", "minecraft:trident".into());
    dropped.put_compound("Item", item);
    assert!(!Content::base().can_restore(&cart));
    assert!(!Content::base().can_restore(&dropped));
    assert!(!Content::parse(DISTRIBUTION, "pigs")?.can_restore(&cart));
    assert!(!Content::parse(DISTRIBUTION, "magma_cube")?.can_restore(&cart));
    let profile = Content::parse(DISTRIBUTION, "pigs,magma_cube,tridents")?;
    assert!(profile.can_restore(&cart));
    assert!(profile.can_restore(&dropped));
    Ok(())
}

#[tokio::test]
async fn livestock_selection_filters_world_spawns_and_creative_eggs() -> io::Result<()> {
    use crate::entity::r#type::from_type;
    use crate::net::bedrock::mixed_content_session;
    use sculith_data::item_stack::ItemStack;
    use sculith_util::{GameMode, math::vector3::Vector3};
    use std::sync::Arc;
    use uuid::Uuid;

    for (selection, pigs, cows, herd, sea) in [
        ("none", false, false, false, false),
        ("pigs", true, false, false, false),
        ("cows", false, true, false, false),
        ("livestock", true, true, true, false),
        ("guardians", false, false, false, true),
        ("all", true, true, true, true),
    ] {
        let root = tempfile::tempdir()?;
        install_for_test(&root)?;
        let (_server, world, players, client) = mixed_content_session(&root, selection).await;
        let pos = Vector3::new(11.0, 100.0, 10.5);
        for (kind, egg, enabled) in [
            (&EntityType::PIG, &Item::PIG_SPAWN_EGG, pigs),
            (&EntityType::COW, &Item::COW_SPAWN_EGG, cows),
            (&EntityType::GOAT, &Item::GOAT_SPAWN_EGG, herd),
            (&EntityType::CHICKEN, &Item::CHICKEN_SPAWN_EGG, herd),
            (&EntityType::SHEEP, &Item::SHEEP_SPAWN_EGG, herd),
            (&EntityType::GUARDIAN, &Item::GUARDIAN_SPAWN_EGG, sea),
            (
                &EntityType::ELDER_GUARDIAN,
                &Item::ELDER_GUARDIAN_SPAWN_EGG,
                sea,
            ),
        ] {
            let actor = from_type(kind, pos, &world, Uuid::new_v4());
            let id = actor.get_entity().entity_id;
            assert_eq!(world.spawn_entity(actor), enabled, "{selection}");
            assert_eq!(world.get_entity_by_id(id).is_some(), enabled);
            for player in &players {
                let old = player.gamemode.load();
                player.gamemode.store(GameMode::Creative);
                assert_eq!(
                    player.allow_creative_change(36, &ItemStack::new(1, egg)),
                    enabled,
                    "{selection}"
                );
                player.gamemode.store(old);
            }
        }
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn module_selection_controls_spawns_creative_and_actual_trades()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::entity::{
        Entity,
        mob::Mob,
        passive::villager::{VillagerData, VillagerEntity, VillagerProfession, VillagerType},
        r#type::from_type,
    };
    use crate::net::bedrock::mixed_content_session;
    use sculith_data::item_stack::ItemStack;
    use sculith_inventory::{
        Inventory, merchant::merchant_screen_handler::MerchantScreenHandler,
        screen_handler::ScreenHandler,
    };
    use sculith_protocol::java::server::play::SlotActionType;
    use sculith_util::{GameMode, math::vector3::Vector3};
    use std::sync::{Arc, PoisonError, atomic::Ordering::Relaxed};
    use uuid::Uuid;

    for (selection, cube, villagers, trading) in [
        ("none", false, false, false),
        ("magma_cube", true, false, false),
        ("villagers", false, true, false),
        ("villager_trading", false, true, true),
        ("all", true, true, true),
    ] {
        let root = tempfile::tempdir()?;
        install_for_test(&root)?;
        let (server, world, players, client) = mixed_content_session(&root, selection).await;
        let pos = Vector3::new(11.0, 100.0, 10.5);
        let actor = from_type(&EntityType::MAGMA_CUBE, pos, &world, Uuid::new_v4());
        let id = actor.get_entity().entity_id;
        assert_eq!(world.spawn_entity(actor), cube, "{selection}");
        assert_eq!(world.get_entity_by_id(id).is_some(), cube);
        for player in &players {
            let old = player.gamemode.load();
            player.gamemode.store(GameMode::Creative);
            let egg = ItemStack::new(1, &Item::MAGMA_CUBE_SPAWN_EGG);
            assert_eq!(player.allow_creative_change(36, &egg), cube);
            player.gamemode.store(old);
            let merchant =
                VillagerEntity::new(Entity::new(world.clone(), pos, &EntityType::VILLAGER));
            merchant.set_villager_data(VillagerData::new(
                VillagerType::Plains,
                VillagerProfession::Farmer,
                1,
            ));
            assert_eq!(world.spawn_entity(merchant.clone()), villagers);
            assert_eq!(
                merchant.mob_interact(player, &mut ItemStack::EMPTY.clone()),
                trading
            );
            assert_eq!(merchant.is_trading.load(Relaxed), trading, "{selection}");
            if !trading {
                continue;
            }
            {
                let screen = player
                    .current_screen_handler
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let mut handler = screen.lock().unwrap_or_else(PoisonError::into_inner);
                let handler = handler
                    .as_any_mut()
                    .downcast_mut::<MerchantScreenHandler>()
                    .ok_or_else(|| io::Error::other("missing merchant screen"))?;
                let offer = handler
                    .offers
                    .first()
                    .ok_or_else(|| io::Error::other("missing farmer offer"))?;
                let payment = offer.base_cost_a.0.as_ref().clone();
                let output = offer.output.0.item;
                assert!(server.content.item(output) && server.content.item(payment.item));
                merchant.merchant_inventory.set_stack(0, payment);
                handler.update_result_slot();
                assert_eq!(merchant.merchant_inventory.get_stack(2).item.id, output.id);
                if player.client.bedrock().is_some() {
                    assert!(handler.complete_bedrock_trade(player.as_ref()));
                } else {
                    handler.on_slot_click(2, 0, SlotActionType::Pickup, player.as_ref());
                }
                assert_eq!(handler.offers[0].uses, 1);
                assert!(merchant.merchant_inventory.get_stack(0).is_empty());
            };
            assert_eq!(
                merchant
                    .offers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)[0]
                    .uses,
                1
            );
            player.close_handled_screen();
            assert!(!merchant.is_trading.load(Relaxed));
        }
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
    }
    Ok(())
}

#[test]
fn full_pack_exports_the_26_4_catalogue() -> io::Result<()> {
    use crate::net::bedrock::play::player_inventory::creative_item;
    use sculith_data::{
        BlockState, BlockStateId, bedrock_creative::CREATIVE_ENTRIES,
        item::JavaToBedrockItemMapping,
    };

    let all = Content::parse(DISTRIBUTION, "all")?;
    for id in 1658..1686 {
        let item =
            Item::from_id(id).ok_or_else(|| io::Error::other(format!("missing item {id}")))?;
        assert!(all.item(item));
        assert!(item.java_26_3_id() < 1658);
        let mapping = JavaToBedrockItemMapping::from_java_item_id(item.id)
            .ok_or_else(|| io::Error::other(format!("missing Bedrock item {id}")))?;
        assert!(
            CREATIVE_ENTRIES.iter().any(|entry| {
                creative_item(entry, false).is_some_and(|choice| choice.id == item.id)
                    && entry.block_state == mapping.bedrock_block_state
            }),
            "{}",
            item.registry_key
        );
    }
    for (item, expected) in [
        (&Item::SULFUR, "minecraft:sulfur"),
        (&Item::SULFUR_BRICK_STAIRS, "minecraft:sulfur_brick_stairs"),
        (&Item::STRAW_BED, "minecraft:straw_bed"),
        (&Item::STONE_SLAB, "minecraft:normal_stone_slab"),
        (&Item::MUSIC_DISC_BOUNCE, "minecraft:music_disc_bounce"),
    ] {
        let mapping = JavaToBedrockItemMapping::from_java_item_id(item.id)
            .ok_or_else(|| io::Error::other(format!("missing mapping for {expected}")))?;
        assert_eq!(mapping.bedrock_item.registry_key, expected);
        assert!(
            CREATIVE_ENTRIES.iter().any(|entry| {
                creative_item(entry, false).is_some_and(|choice| choice.id == item.id)
                    && entry.block_state == mapping.bedrock_block_state
            }),
            "{expected}"
        );
    }
    for raw in 35723..37838 {
        let state = BlockStateId::new_or_air(raw);
        let hash = BlockState::to_be_network_id(state);
        assert_ne!(
            hash,
            BlockState::to_be_network_id(BlockStateId::AIR),
            "state {raw}"
        );
        assert!(state.java_26_3_id() < 35723);
        assert_ne!(
            BlockState::legacy_bedrock_network_id(hash),
            hash,
            "state {raw}"
        );
    }
    Ok(())
}

#[test]
fn adventure_modules_keep_their_own_loot_and_projectiles() -> io::Result<()> {
    let vaults = Content::parse(DISTRIBUTION, "trial_chambers")?;
    for kind in [
        &EntityType::BREEZE_WIND_CHARGE,
        &EntityType::OMINOUS_ITEM_SPAWNER,
        &EntityType::TRIDENT,
        &EntityType::SMALL_FIREBALL,
    ] {
        assert!(vaults.entity(kind), "{}", kind.resource_name);
    }
    for item in [
        &Item::VAULT,
        &Item::TRIAL_KEY,
        &Item::OMINOUS_TRIAL_KEY,
        &Item::HEAVY_CORE,
        &Item::BREEZE_ROD,
        &Item::MACE,
        &Item::CHAINMAIL_HELMET,
        &Item::DIAMOND_AXE,
        &Item::HONEY_BOTTLE,
        &Item::MUSIC_DISC_PRECIPICE,
        &Item::FLOW_BANNER_PATTERN,
        &Item::BOLT_ARMOR_TRIM_SMITHING_TEMPLATE,
    ] {
        assert!(vaults.item(item), "{}", item.registry_key);
    }
    assert!(!vaults.entity(&EntityType::SHULKER));
    let city = Content::parse(DISTRIBUTION, "end_cities")?;
    for kind in [
        &EntityType::SHULKER,
        &EntityType::SHULKER_BULLET,
        &EntityType::ITEM_FRAME,
        &EntityType::FIREWORK_ROCKET,
    ] {
        assert!(city.entity(kind), "{}", kind.resource_name);
    }
    for item in [
        &Item::ELYTRA,
        &Item::FIREWORK_ROCKET,
        &Item::DRAGON_HEAD,
        &Item::SHULKER_SHELL,
        &Item::SHULKER_BOX,
        &Item::PURPLE_SHULKER_BOX,
        &Item::SPIRE_ARMOR_TRIM_SMITHING_TEMPLATE,
    ] {
        assert!(city.item(item), "{}", item.registry_key);
    }
    assert!(!city.entity(&EntityType::ENDER_DRAGON));
    let end = Content::parse(DISTRIBUTION, "end_portal,end_cities")?;
    assert!(end.entity(&EntityType::ENDER_DRAGON) && end.entity(&EntityType::END_CRYSTAL));
    assert!(end.entity(&EntityType::SHULKER) && end.item(&Item::END_CRYSTAL));
    assert!(end.item(&Item::GLASS) && end.item(&Item::GHAST_TEAR));
    assert!(!end.item(&Item::TRIAL_KEY));
    Ok(())
}

#[test]
fn redstone_tools_and_beekeeping_can_be_selected_without_loading_the_herd() -> io::Result<()> {
    let machines = Content::parse(DISTRIBUTION, "redstone")?;
    for item in [
        &Item::HOPPER,
        &Item::CRAFTER,
        &Item::STICKY_PISTON,
        &Item::SLIME_BLOCK,
        &Item::HONEY_BLOCK,
        &Item::WAXED_WEATHERED_COPPER_BULB,
        &Item::TARGET,
        &Item::DAYLIGHT_DETECTOR,
        &Item::DROPPER,
        &Item::OBSERVER,
        &Item::OAK_BUTTON,
        &Item::OAK_PRESSURE_PLATE,
    ] {
        assert!(machines.item(item), "{}", item.registry_key);
    }
    assert!(!machines.entity(&EntityType::BEE));
    let apiary = Content::parse(DISTRIBUTION, "mob_bee")?;
    for item in [
        &Item::BEEHIVE,
        &Item::BEE_NEST,
        &Item::HONEY_BOTTLE,
        &Item::HONEYCOMB,
        &Item::HONEY_BLOCK,
        &Item::HONEYCOMB_BLOCK,
        &Item::DANDELION,
        &Item::CAMPFIRE,
        &Item::SHEARS,
    ] {
        assert!(apiary.item(item), "{}", item.registry_key);
    }
    assert!(apiary.entity(&EntityType::BEE) && !apiary.entity(&EntityType::COW));
    assert!(!apiary.item(&Item::CRAFTER));
    Ok(())
}

#[test]
fn assembly_modules_keep_summoning_materials_and_boss_rewards() -> io::Result<()> {
    let copper = Content::parse(DISTRIBUTION, "mob_copper_golem")?;
    assert!(copper.entity(&EntityType::COPPER_GOLEM));
    assert!(!copper.entity(&EntityType::IRON_GOLEM));
    for item in [
        &Item::EXPOSED_COPPER,
        &Item::OXIDIZED_COPPER_CHEST,
        &Item::WAXED_WEATHERED_COPPER,
        &Item::WAXED_OXIDIZED_COPPER_CHEST,
        &Item::COPPER_GOLEM_STATUE,
        &Item::OXIDIZED_COPPER_GOLEM_STATUE,
        &Item::CHEST,
        &Item::TRAPPED_CHEST,
        &Item::SHEARS,
        &Item::IRON_AXE,
        &Item::JACK_O_LANTERN,
    ] {
        assert!(copper.item(item), "{}", item.registry_key);
    }
    let boss = Content::parse(DISTRIBUTION, "mob_wither")?;
    assert!(boss.entity(&EntityType::WITHER) && boss.entity(&EntityType::WITHER_SKULL));
    for item in [
        &Item::WITHER_SKELETON_SKULL,
        &Item::SOUL_SAND,
        &Item::SOUL_SOIL,
        &Item::NETHER_STAR,
        &Item::BEACON,
    ] {
        assert!(boss.item(item), "{}", item.registry_key);
    }
    assert!(!boss.entity(&EntityType::COPPER_GOLEM));
    for module in ["mob_iron_golem", "mob_snow_golem"] {
        let golem = Content::parse(DISTRIBUTION, module)?;
        assert!(golem.item(&Item::CARVED_PUMPKIN) && golem.item(&Item::JACK_O_LANTERN));
        assert!(!golem.entity(&EntityType::WITHER));
    }
    Ok(())
}

#[test]
fn raids_provide_the_full_wave_roster_without_enabling_unrelated_content() -> io::Result<()> {
    let raids = Content::parse(DISTRIBUTION, "raids")?;
    for actor in [
        &EntityType::VILLAGER,
        &EntityType::VINDICATOR,
        &EntityType::EVOKER,
        &EntityType::EVOKER_FANGS,
        &EntityType::VEX,
        &EntityType::PILLAGER,
        &EntityType::RAVAGER,
        &EntityType::WITCH,
        &EntityType::SPLASH_POTION,
        &EntityType::ARROW,
    ] {
        assert!(raids.entity(actor), "{}", actor.resource_name);
    }
    for item in [
        &Item::OMINOUS_BOTTLE,
        &Item::BELL,
        &Item::WHITE_BED,
        &Item::WHITE_BANNER,
        &Item::IRON_AXE,
        &Item::CROSSBOW,
        &Item::ARROW,
        &Item::POTION,
        &Item::SPLASH_POTION,
        &Item::TOTEM_OF_UNDYING,
    ] {
        assert!(raids.item(item), "{}", item.id);
    }
    assert!(!raids.entity(&EntityType::BREEZE));
    assert!(!raids.entity(&EntityType::ENDER_DRAGON));
    assert!(!raids.item(&Item::TRIAL_KEY));
    assert!(!Content::parse(DISTRIBUTION, "villagers")?.entity(&EntityType::PILLAGER));
    Ok(())
}

#[test]
fn fishing_and_barter_keep_the_enchanted_output_without_extra_mobs() -> io::Result<()> {
    let fishing = Content::parse(DISTRIBUTION, "fishing")?;
    let barter = Content::parse(DISTRIBUTION, "mob_piglin")?;
    assert!(fishing.entity(&EntityType::FISHING_BOBBER));
    assert!(!barter.entity(&EntityType::FISHING_BOBBER));
    assert!(barter.entity(&EntityType::PIGLIN));
    assert!(!fishing.entity(&EntityType::PIGLIN));
    for pack in [&fishing, &barter] {
        for item in [&Item::ENCHANTED_BOOK, &Item::BOOK, &Item::POTION] {
            assert!(pack.item(item), "{}", item.registry_key);
        }
        assert!(!pack.item(&Item::VILLAGER_SPAWN_EGG));
    }
    Ok(())
}

#[test]
fn excavation_keeps_the_brush_and_six_loot_sources_separate_from_armadillos() -> io::Result<()> {
    let excavation = Content::parse(DISTRIBUTION, "archaeology")?;
    let animals = Content::parse(DISTRIBUTION, "mob_armadillo")?;
    for item in [
        &Item::BRUSH,
        &Item::COPPER_INGOT,
        &Item::FEATHER,
        &Item::STICK,
        &Item::SUSPICIOUS_SAND,
        &Item::SUSPICIOUS_GRAVEL,
        &Item::SAND,
        &Item::GRAVEL,
        &Item::DECORATED_POT,
        &Item::PRIZE_POTTERY_SHERD,
        &Item::BREWER_POTTERY_SHERD,
        &Item::BLADE_POTTERY_SHERD,
        &Item::SNIFFER_EGG,
        &Item::HOST_ARMOR_TRIM_SMITHING_TEMPLATE,
        &Item::MUSIC_DISC_RELIC,
    ] {
        assert!(excavation.item(item), "{}", item.registry_key);
    }
    assert!(animals.item(&Item::BRUSH));
    assert!(!animals.item(&Item::SUSPICIOUS_SAND));
    assert!(!animals.item(&Item::SUSPICIOUS_GRAVEL));
    assert!(!excavation.entity(&EntityType::ARMADILLO));
    assert!(!excavation.entity(&EntityType::SNIFFER));
    assert!(Content::parse(DISTRIBUTION, "archaeology,mob_sniffer")?.entity(&EntityType::SNIFFER));
    Ok(())
}

#[test]
fn warden_and_amphibian_inputs_stay_in_their_own_modules() -> io::Result<()> {
    let deep = Content::parse(DISTRIBUTION, "mob_warden")?;
    for item in [
        &Item::SCULK_SHRIEKER,
        &Item::SCULK_SENSOR,
        &Item::SCULK_CATALYST,
        &Item::WHITE_WOOL,
    ] {
        assert!(deep.item(item), "{}", item.registry_key);
    }
    let tadpole = Content::parse(DISTRIBUTION, "mob_tadpole")?;
    assert!(tadpole.item(&Item::SLIME_BALL));
    let axolotl = Content::parse(DISTRIBUTION, "mob_axolotl")?;
    for item in [
        &Item::AXOLOTL_BUCKET,
        &Item::WATER_BUCKET,
        &Item::TROPICAL_FISH_BUCKET,
    ] {
        assert!(axolotl.item(item), "{}", item.registry_key);
    }
    assert!(!deep.entity(&EntityType::AXOLOTL));
    assert!(!axolotl.entity(&EntityType::WARDEN));
    assert!(!tadpole.entity(&EntityType::WARDEN));
    Ok(())
}

#[test]
fn cartography_is_independent_from_frames_villagers_and_combat() -> io::Result<()> {
    let maps = Content::parse(DISTRIBUTION, "cartography")?;
    for item in [
        &Item::MAP,
        &Item::FILLED_MAP,
        &Item::CARTOGRAPHY_TABLE,
        &Item::GLASS_PANE,
        &Item::PAPER,
        &Item::COMPASS,
        &Item::WOODLAND_MANSION_MAP,
        &Item::BURIED_TRIAL_CHAMBERS_MAP,
    ] {
        assert!(maps.item(item), "{}", item.registry_key);
    }
    assert!(!maps.entity(&EntityType::ITEM_FRAME));
    assert!(!maps.entity(&EntityType::VILLAGER));
    assert!(!maps.villager_trading);
    let group = Content::parse(DISTRIBUTION, "cartography,decorations")?;
    assert!(group.entity(&EntityType::ITEM_FRAME));
    assert!(group.item(&Item::GLOW_ITEM_FRAME));
    assert!(!group.entity(&EntityType::EVOKER));
    let raid = Content::parse(DISTRIBUTION, "raids")?;
    for item in [&Item::IRON_SWORD, &Item::SPLASH_POTION, &Item::POTION] {
        assert!(raid.item(item), "{}", item.registry_key);
    }
    for mob in [
        &EntityType::EVOKER_FANGS,
        &EntityType::VEX,
        &EntityType::SPLASH_POTION,
    ] {
        assert!(raid.entity(mob));
    }
    assert!(Content::parse(DISTRIBUTION, "mob_vex")?.item(&Item::IRON_SWORD));
    Ok(())
}

#[test]
fn charged_creeper_drops_do_not_enable_the_victims() -> io::Result<()> {
    let creeper = Content::parse(DISTRIBUTION, "mob_creeper")?;
    assert!(creeper.entity(&EntityType::CREEPER));
    assert!(creeper.entity(&EntityType::AREA_EFFECT_CLOUD));
    for item in [
        &Item::FLINT_AND_STEEL,
        &Item::FIRE_CHARGE,
        &Item::CREEPER_HEAD,
        &Item::ZOMBIE_HEAD,
        &Item::SKELETON_SKULL,
        &Item::WITHER_SKELETON_SKULL,
        &Item::PIGLIN_HEAD,
        &Item::MUSIC_DISC_CAT,
    ] {
        assert!(creeper.item(item), "{}", item.registry_key);
    }
    assert!(!creeper.entity(&EntityType::PIGLIN));
    assert!(!creeper.entity(&EntityType::WITHER_SKELETON));
    let maps = Content::parse(DISTRIBUTION, "cartography")?;
    assert!(!maps.item(&Item::CREEPER_HEAD));
    assert!(!maps.item(&Item::PIGLIN_HEAD));
    Ok(())
}
