//! Alternate vanilla spellings observed on BDS. The command registries stay canonical.
use sculith_data::{
    Block, entity::EntityType, item::JavaToBedrockItemMapping as Mapping, tag::RegistryKey,
};

use crate::entity::entity_type_to_bedrock_identifier;

// Restrict the reverse lookup to unambiguous item/block pairs. In particular, a
// display fallback, a shared boat ID, or a state-specific name is not an alias.
const BLOCK_ITEMS: &[Mapping] = &[
    Mapping::BRICKS,
    Mapping::COBWEB,
    Mapping::DEAD_BUSH,
    Mapping::DIRT_PATH,
    Mapping::END_STONE_BRICKS,
    Mapping::END_STONE_BRICK_STAIRS,
    Mapping::FLOWERING_AZALEA_LEAVES,
    Mapping::FROGSPAWN,
    Mapping::JACK_O_LANTERN,
    Mapping::LIGHT_GRAY_GLAZED_TERRACOTTA,
    Mapping::LILY_PAD,
    Mapping::MAGMA_BLOCK,
    Mapping::MELON,
    Mapping::NETHER_QUARTZ_ORE,
    Mapping::NOTE_BLOCK,
    Mapping::OAK_BUTTON,
    Mapping::OAK_DOOR,
    Mapping::OAK_FENCE_GATE,
    Mapping::OAK_PRESSURE_PLATE,
    Mapping::OAK_TRAPDOOR,
    Mapping::POWERED_RAIL,
    Mapping::PRISMARINE_BRICK_STAIRS,
    Mapping::RED_NETHER_BRICKS,
    Mapping::ROOTED_DIRT,
    Mapping::SHULKER_BOX,
    Mapping::SLIME_BLOCK,
    Mapping::SMALL_DRIPLEAF,
    Mapping::SNOW,
    Mapping::STONE_STAIRS,
    Mapping::SPAWNER,
    Mapping::STONECUTTER,
    Mapping::TERRACOTTA,
    Mapping::WAXED_COPPER_BLOCK,
];
const ITEMS_ONLY: &[Mapping] = &[
    Mapping::GLOW_ITEM_FRAME,
    Mapping::ITEM_FRAME,
    Mapping::LIGHT,
    Mapping::MAP,
    Mapping::NETHER_BRICK,
    Mapping::STONE_SLAB,
    Mapping::ZOMBIFIED_PIGLIN_SPAWN_EGG,
];
// A block may have no inventory form or use a different network name.
// All states of these blocks are checked against the Bedrock palette below.
const BLOCKS_ONLY: &[(&str, &Block)] = &[
    ("minecraft:acacia_standing_sign", &Block::ACACIA_SIGN),
    ("minecraft:bamboo_standing_sign", &Block::BAMBOO_SIGN),
    ("minecraft:beetroot", &Block::BEETROOTS),
    ("minecraft:birch_standing_sign", &Block::BIRCH_SIGN),
    ("minecraft:cherry_standing_sign", &Block::CHERRY_SIGN),
    ("minecraft:crimson_standing_sign", &Block::CRIMSON_SIGN),
    ("minecraft:darkoak_standing_sign", &Block::DARK_OAK_SIGN),
    ("minecraft:darkoak_wall_sign", &Block::DARK_OAK_WALL_SIGN),
    ("minecraft:jungle_standing_sign", &Block::JUNGLE_SIGN),
    ("minecraft:mangrove_standing_sign", &Block::MANGROVE_SIGN),
    ("minecraft:nether_brick", &Block::NETHER_BRICKS),
    ("minecraft:pale_oak_standing_sign", &Block::PALE_OAK_SIGN),
    ("minecraft:poplar_standing_sign", &Block::POPLAR_SIGN),
    ("minecraft:portal", &Block::NETHER_PORTAL),
    ("minecraft:reeds", &Block::SUGAR_CANE),
    ("minecraft:spruce_standing_sign", &Block::SPRUCE_SIGN),
    ("minecraft:standing_sign", &Block::OAK_SIGN),
    ("minecraft:trip_wire", &Block::TRIPWIRE),
    ("minecraft:wall_sign", &Block::OAK_WALL_SIGN),
    ("minecraft:warped_standing_sign", &Block::WARPED_SIGN),
];
const ENTITIES: &[&EntityType] = &[
    &EntityType::END_CRYSTAL,
    &EntityType::EVOKER,
    &EntityType::EVOKER_FANGS,
    &EntityType::EXPERIENCE_BOTTLE,
    &EntityType::EXPERIENCE_ORB,
    &EntityType::FIREWORK_ROCKET,
    &EntityType::TROPICAL_FISH,
    &EntityType::WIND_CHARGE,
    &EntityType::ZOMBIFIED_PIGLIN,
];

pub(super) fn entries(registry: RegistryKey) -> impl Iterator<Item = (&'static str, &'static str)> {
    let blocks = if matches!(registry, RegistryKey::Item | RegistryKey::Block) {
        BLOCK_ITEMS
    } else {
        &[]
    };
    let extra = if registry == RegistryKey::Item {
        ITEMS_ONLY
    } else {
        &[]
    };
    let block_states = if registry == RegistryKey::Block {
        BLOCKS_ONLY
    } else {
        &[]
    };
    let entities = if registry == RegistryKey::EntityType {
        ENTITIES
    } else {
        &[]
    };
    blocks
        .iter()
        .chain(extra)
        .map(|entry| {
            (
                entry.bedrock_item.registry_key,
                entry.java_item.registry_key,
            )
        })
        .chain(
            block_states
                .iter()
                .map(|&(alias, block)| (alias, block.name)),
        )
        .chain(entities.iter().map(|entity| {
            (
                entity_type_to_bedrock_identifier(entity),
                entity.resource_name,
            )
        }))
}

pub(super) fn resolve(registry: RegistryKey, id: &str) -> Option<&'static str> {
    let path = id.strip_prefix("minecraft:").unwrap_or(id);
    entries(registry).find_map(|(alias, canonical)| {
        (alias.strip_prefix("minecraft:") == Some(path)).then_some(canonical)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_command::{
        ArgumentType,
        argument_types::{
            block::BlockArgumentType,
            item::ItemStackArgumentType,
            resource::{ENTITY_TYPE_ARGUMENT, ENTITY_TYPE_REGISTRY, ResourceArgument},
        },
        string_reader::StringReader,
    };
    use sculith_data::{BlockState, BlockStateId, item::Item};
    use sculith_util::{PermissionLvl, math::position::BlockPos};
    use std::sync::Arc;

    use crate::{
        block::entities::command_block::CommandBlockEntity,
        command::{CommandSender, CommandSource},
        entity::r#type::from_type,
        net::bedrock::play_input_session,
    };

    #[test]
    fn aliases_do_not_shadow_vanilla_or_cross_registries() {
        for mapping in BLOCK_ITEMS.iter().chain(ITEMS_ONLY) {
            let alias = mapping.bedrock_item.registry_key;
            assert!(Item::from_registry_key(alias).is_none());
            let roundtrip = Mapping::from_bedrock(mapping.bedrock_item.id, 0);
            assert_eq!(
                roundtrip.map(|m| m.java_item.id),
                Some(mapping.java_item.id),
                "{alias}"
            );
        }
        for entity in ENTITIES {
            assert!(entity.summonable);
            assert!(EntityType::from_name(entity_type_to_bedrock_identifier(entity)).is_none());
        }
        for name in ["boat", "chest_boat", "arrow", "npc"] {
            assert!(resolve(RegistryKey::EntityType, name).is_none());
        }
        assert!(resolve(RegistryKey::Block, "frame").is_none());
        assert!(resolve(RegistryKey::Block, "light_block_7").is_none());
        assert!(resolve(RegistryKey::Item, "nether_brick").is_none());
        assert!(resolve(RegistryKey::Item, "snow").is_none());
        assert!(resolve(RegistryKey::Item, "example:web").is_none());
    }

    #[test]
    fn block_aliases_match_every_state_in_the_bedrock_palette()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_nbt::{
            Nbt,
            deserializer::{NbtReadHelper, NbtReadHelperBedrock},
        };
        use std::{collections::HashMap, io::Cursor};
        let palette = include_bytes!("../../../../assets/bedrock/block_states.nbt");
        let mut reader = NbtReadHelperBedrock::new(Cursor::new(palette.as_slice()));
        let mut names = HashMap::new();
        while reader.reader().position() < palette.len() as u64 {
            let entry = Nbt::read(&mut reader)?;
            let network = entry
                .get_int("network_id")
                .ok_or("network ID")?
                .cast_unsigned();
            let name = entry
                .get_string("name")
                .ok_or("block identifier")?
                .to_owned();
            assert!(names.insert(network, name).is_none());
        }
        let mut aliases = HashMap::new();
        for (alias, canonical) in entries(RegistryKey::Block) {
            assert!(Block::from_name(alias).is_none());
            let block = Block::from_name(canonical).ok_or("missing canonical block")?;
            assert!(aliases.insert(block.name, alias).is_none());
        }
        for id in (0..BlockStateId::COUNT).filter_map(BlockStateId::new) {
            let network = BlockState::to_be_network_id(id);
            if let Some(alias) = aliases.get(Block::from_state_id(id).name) {
                assert_eq!(names.get(&network).map(String::as_str), Some(*alias));
                assert_eq!(BlockState::legacy_bedrock_network_id(network), network);
            }
        }
        Ok(())
    }

    fn parsed_name(
        registry: RegistryKey,
        input: &str,
        source: &CommandSource,
    ) -> Option<&'static str> {
        let mut reader = StringReader::new(input);
        let name = match registry {
            RegistryKey::Item => {
                ItemStackArgumentType
                    .parse_with_source(&mut reader, source)
                    .ok()?
                    .item
                    .registry_key
            }
            RegistryKey::Block => {
                BlockArgumentType
                    .parse_with_source(&mut reader, source)
                    .ok()?
                    .block
                    .name
            }
            RegistryKey::EntityType => {
                ENTITY_TYPE_ARGUMENT
                    .parse_with_source(&mut reader, source)
                    .ok()?
                    .downcast_ref::<EntityType>()?
                    .resource_name
            }
            _ => return None,
        };
        (!reader.can_read_char()).then_some(name)
    }

    #[tokio::test]
    async fn bedrock_names_follow_sender_across_execute_and_command_blocks()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        player.permission_lvl.store(PermissionLvl::Four);
        let source = CommandSender::Player(player).into_source(&server);
        let cow = from_type(
            &EntityType::COW,
            source.position,
            &world,
            uuid::Uuid::new_v4(),
        );
        let as_cow = source.clone().with_entity(cow);
        let console_as_player = source.clone().with_output(CommandSender::Console);
        let command_block = CommandSender::CommandBlock(
            Arc::new(CommandBlockEntity::new(
                BlockPos::new(0, 64, 0),
                false,
                false,
            )),
            world.clone(),
        );
        let block = as_cow.clone().with_output(command_block);
        for kind in [
            RegistryKey::Item,
            RegistryKey::Block,
            RegistryKey::EntityType,
        ] {
            for (qualified, canonical) in entries(kind) {
                let short = qualified
                    .strip_prefix("minecraft:")
                    .ok_or("missing namespace")?;
                for text in [short, qualified] {
                    for sender in [&source, &as_cow, &block] {
                        assert_eq!(parsed_name(kind, text, sender), Some(canonical), "{text}");
                    }
                    assert_eq!(parsed_name(kind, text, &console_as_player), None, "{text}");
                }
                assert_eq!(
                    parsed_name(kind, canonical, &console_as_player),
                    Some(canonical)
                );
                assert_eq!(parsed_name(kind, &format!("plugin:{short}"), &source), None);
            }
        }
        let custom = ResourceArgument(ENTITY_TYPE_REGISTRY, &|_| None);
        assert!(
            custom
                .parse_with_source(&mut StringReader::new("xp_orb"), &source)
                .is_err()
        );
        {
            let dispatcher = server.command_dispatcher.load();
            for command in [
                "give @s web[!max_stack_size] 2",
                "setblock ~ ~ ~ minecraft:lit_pumpkin[facing=east]",
                "summon minecraft:evocation_illager ~ ~ ~ {NoAI:1b}",
                "execute as @s run summon ender_crystal",
            ] {
                let parsed = dispatcher.parse_input(command, &source);
                assert!(
                    parsed.errors.is_empty() && !parsed.reader.can_read_char(),
                    "{command}"
                );
                assert_eq!(parsed.context.build(command).input, command);
            }
        }
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
