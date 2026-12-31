use super::*;
use sculith_data::{item::Item, item_stack::ItemStack};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::position::BlockPos;

const PRIVATE: &str = "chamber_server_only_loot_and_participants";

fn fixture() -> Result<ChunkData, Box<dyn std::error::Error>> {
    let chunk = ChunkData::empty(0, 0);
    let mut actors = chunk
        .pending_block_entities
        .try_lock()
        .map_err(|_| "busy chunk")?;
    let mut secret = NbtCompound::new();
    secret.put_string("loot_table", PRIVATE.into());
    let mut entity = NbtCompound::new();
    entity.put_string("id", "minecraft:breeze".into());
    let mut spawn = NbtCompound::new();
    spawn.put_compound("entity", entity);
    spawn.put_compound("equipment", secret.clone());
    let mut trial = NbtCompound::new();
    trial.put_string("id", "minecraft:trial_spawner".into());
    trial.put_compound("spawn_data", spawn);
    trial.put_long("next_mob_spawns_at", 40);
    trial.put_compound("normal_config", secret.clone());
    trial.put_string("ejecting_loot_table", PRIVATE.into());
    actors.insert(BlockPos::new(1, 78, 1), trial);

    let mut key = NbtCompound::new();
    ItemStack::new(1, &Item::OMINOUS_TRIAL_KEY).write_item_stack(&mut key);
    let mut shared = NbtCompound::new();
    shared.put_compound("display_item", key);
    shared.put_list(
        "connected_players",
        vec![NbtTag::uuid(uuid::Uuid::from_u128(18))],
    );
    let mut vault = NbtCompound::new();
    vault.put_string("id", "minecraft:vault".into());
    vault.put_compound("shared_data", shared);
    vault.put_compound("server_data", secret);
    actors.insert(BlockPos::new(2, 78, 2), vault);
    drop(actors);
    Ok(chunk)
}

fn contains(bytes: &[u8], marker: &str) -> bool {
    bytes
        .windows(marker.len())
        .any(|window| window == marker.as_bytes())
}

#[test]
fn trial_chamber_initial_java_chunk_hides_server_tags() -> Result<(), Box<dyn std::error::Error>> {
    let chunk = fixture()?;
    for version in [JavaMinecraftVersion::V_26_3, JavaMinecraftVersion::V_26_4] {
        let mut bytes = Vec::new();
        write_chunk_data(&chunk, &mut bytes, &version).map_err(|_| "chunk encoding")?;
        assert!(!contains(&bytes, PRIVATE));
        assert!(contains(&bytes, "next_mob_spawns_at"));
        assert!(contains(&bytes, "connected_players"));
    }
    Ok(())
}

#[test]
fn trial_chamber_initial_java_chunk_projects_the_running_pack()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::net::java::chunk_data::{CChunkData, CWorldChunkData};
    use sculith_protocol::{ClientPacket, MultiVersionJavaPacket};

    let chunk = fixture()?;
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    for selection in ["all", "none", "trial_chambers"] {
        let content = crate::content::Content::load(&folder.path().join("packs"), selection)?;
        for version in [JavaMinecraftVersion::V_26_3, JavaMinecraftVersion::V_26_4] {
            let mut bytes = Vec::new();
            let biomes = BiomeRegistry::vanilla(version);
            write_chunk_data_with_content(&chunk, &mut bytes, version, Some(&content), biomes)
                .map_err(|_| "chunk encoding")?;
            let mut resend = Vec::new();
            assert_eq!(CWorldChunkData::to_id(version), CChunkData::to_id(version));
            CWorldChunkData(&chunk, &content, biomes)
                .write_packet_data(&mut resend, &version)
                .map_err(|_| "biome resend")?;
            for body in [&bytes, &resend] {
                assert!(!contains(body, PRIVATE));
                assert!(!contains(body, "server_data"));
                assert!(!contains(body, "equipment"));
                assert_eq!(contains(body, "minecraft:breeze"), selection != "none");
                assert_eq!(
                    contains(body, "minecraft:ominous_trial_key"),
                    selection != "none"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn chunks_keep_container_and_command_contents_private() -> Result<(), Box<dyn std::error::Error>> {
    let chunk = ChunkData::empty(0, 0);
    let mut item = NbtCompound::new();
    ItemStack::new(3, &Item::NETHERITE_INGOT).write_item_stack(&mut item);
    let mut chest = NbtCompound::new();
    chest.put_string("id", "minecraft:chest".into());
    chest.put_list("Items", vec![NbtTag::Compound(item)]);
    let mut command = NbtCompound::new();
    command.put_string("id", "minecraft:command_block".into());
    command.put_string("Command", "say hidden_operator_text".into());
    let mut campfire = NbtCompound::new();
    campfire.put_string("id", "minecraft:campfire".into());
    let mut food = NbtCompound::new();
    ItemStack::new(1, &Item::COD).write_item_stack(&mut food);
    campfire.put_list("Items", vec![NbtTag::Compound(food)]);
    campfire.put_string("lock", "hidden_key".into());
    campfire.put_string("plugin_state", PRIVATE.into());
    let mut actors = chunk
        .pending_block_entities
        .lock()
        .map_err(|_| "block entities")?;
    actors.insert(BlockPos::new(1, 78, 1), chest);
    actors.insert(BlockPos::new(2, 78, 1), command);
    actors.insert(BlockPos::new(3, 78, 1), campfire);
    drop(actors);
    for version in [JavaMinecraftVersion::V_26_3, JavaMinecraftVersion::V_26_4] {
        let mut bytes = Vec::new();
        write_chunk_data(&chunk, &mut bytes, &version).map_err(|_| "chunk encoding")?;
        assert!(!contains(&bytes, "netherite_ingot"));
        assert!(!contains(&bytes, "hidden_operator_text"));
        assert!(!contains(&bytes, "hidden_key"));
        assert!(!contains(&bytes, PRIVATE));
        // The food on a campfire is part of how it looks.
        assert!(contains(&bytes, "minecraft:cod"));
    }
    Ok(())
}
