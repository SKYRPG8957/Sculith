use sculith_data::biome::Biome;

use crate::world_info::WorldInfoReader;

use super::*;

const FLAT_LAYERS: &str = r#"{"biome_id":1,"block_layers":[{"block_name":"minecraft:stone","count":3}],"encoding_version":6,"structure_options":null,"world_version":"version.post_1_18"}"#;

fn named_tag(nbt: &mut Vec<u8>, type_id: u8, key: &str, bytes: &[u8]) {
    nbt.push(type_id);
    nbt.extend_from_slice(&u16::try_from(key.len()).unwrap().to_le_bytes());
    nbt.extend_from_slice(key.as_bytes());
    nbt.extend_from_slice(bytes);
}

fn block_entry(nbt: &mut Vec<u8>, name: &str, states: &[u8]) {
    nbt.extend_from_slice(&[sculith_nbt::COMPOUND_ID, 0, 0]);
    let mut string = u16::try_from(name.len()).unwrap().to_le_bytes().to_vec();
    string.extend_from_slice(name.as_bytes());
    named_tag(nbt, sculith_nbt::STRING_ID, "name", &string);
    named_tag(nbt, sculith_nbt::COMPOUND_ID, "states", states);
    nbt.push(0);
}

fn write_world(source: &Path, corrupt: bool, flat_layers: &str) {
    fs::create_dir(source).unwrap();
    let mut nbt = vec![sculith_nbt::COMPOUND_ID, 0, 0];
    named_tag(
        &mut nbt,
        sculith_nbt::LONG_ID,
        "RandomSeed",
        &(-764i64).to_le_bytes(),
    );
    for (name, value) in [
        ("Generator", 2i32),
        ("SpawnX", -3),
        ("SpawnY", -59),
        ("SpawnZ", 3),
    ] {
        named_tag(&mut nbt, sculith_nbt::INT_ID, name, &value.to_le_bytes());
    }
    string_tag(&mut nbt, "FlatWorldLayers", flat_layers);
    nbt.push(0);
    let mut level_dat = STORAGE_VERSION.to_le_bytes().to_vec();
    level_dat.extend_from_slice(&u32::try_from(nbt.len()).unwrap().to_le_bytes());
    level_dat.extend_from_slice(&nbt);
    fs::write(source.join("level.dat"), level_dat).unwrap();

    let db = DB::open(source.join("db"), Options::default()).unwrap();
    let mut key = (-1i32).to_le_bytes().to_vec();
    key.extend_from_slice(&0i32.to_le_bytes());
    key.push(VERSION);
    db.put(&key, &[CHUNK_VERSION]).unwrap();
    key[8] = BIOMES;
    let mut biomes = vec![0; 512];
    biomes.push(1); // Official disk biome palettes can set the low bit.
    biomes.extend_from_slice(&u32::from(Biome::PLAINS.be_network_id).to_le_bytes());
    biomes.extend(std::iter::repeat_n(
        0xff,
        SavedDimension::Overworld.disk_sections() - 1,
    ));
    db.put(&key, &biomes).unwrap();
    key[8] = SUBCHUNK;
    key.push((-4i8).cast_unsigned());
    let mut section = vec![9, 1, (-4i8).cast_unsigned(), 4]; // Two bits per block.
    let mut indices = [0u32; 256];
    let marker = (13 * 16 + 3) * 16 + 4; // Bedrock's X/Z/Y ordering.
    indices[marker / 16] |= 1 << ((marker % 16) * 2);
    let liquid = marker + 1;
    indices[liquid / 16] |= 2 << ((liquid % 16) * 2);
    for word in indices {
        section.extend_from_slice(&word.to_le_bytes());
    }
    section.extend_from_slice(&3u32.to_le_bytes());
    block_entry(&mut section, "minecraft:air", &[0]);
    block_entry(
        &mut section,
        if corrupt {
            "example:unmapped"
        } else {
            "minecraft:diamond_block"
        },
        &[0],
    );
    let mut fluid_state = Vec::new();
    named_tag(
        &mut fluid_state,
        sculith_nbt::INT_ID,
        "liquid_depth",
        &[0; 4],
    );
    fluid_state.push(0);
    block_entry(&mut section, "minecraft:flowing_water", &fluid_state);
    db.put(&key, &section).unwrap();
    key[9] = (-3i8).cast_unsigned();
    db.put(&key, &[9, 0, key[9]]).unwrap();
    db.close().unwrap();
}

fn snapshot(source: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            files.extend(snapshot(&path));
        } else {
            let content = fs::read(&path).unwrap();
            files.insert(path, content);
        }
    }
    files
}

fn string_tag(nbt: &mut Vec<u8>, key: &str, value: &str) {
    let mut bytes = u16::try_from(value.len()).unwrap().to_le_bytes().to_vec();
    bytes.extend_from_slice(value.as_bytes());
    named_tag(nbt, sculith_nbt::STRING_ID, key, &bytes);
}

fn container(nbt: &mut Vec<u8>, kind: &str, x: i32, items: &[(u8, &str, u8)]) {
    container_at(nbt, kind, BlockPos::new(x, -60, 0), items);
}

fn container_at(nbt: &mut Vec<u8>, kind: &str, pos: BlockPos, items: &[(u8, &str, u8)]) {
    nbt.extend_from_slice(&[sculith_nbt::COMPOUND_ID, 0, 0]);
    string_tag(nbt, "id", kind);
    for (name, value) in [("x", pos.0.x), ("y", pos.0.y), ("z", pos.0.z)] {
        named_tag(nbt, sculith_nbt::INT_ID, name, &value.to_le_bytes());
    }
    let mut list = vec![sculith_nbt::COMPOUND_ID];
    list.extend_from_slice(&i32::try_from(items.len()).unwrap().to_le_bytes());
    for &(slot, item, count) in items {
        string_tag(&mut list, "Name", item);
        named_tag(&mut list, sculith_nbt::BYTE_ID, "Slot", &[slot]);
        named_tag(&mut list, sculith_nbt::BYTE_ID, "Count", &[count]);
        list.push(0);
    }
    named_tag(nbt, sculith_nbt::LIST_ID, "Items", &list);
    nbt.push(0);
}

fn paired_chest(
    nbt: &mut Vec<u8>,
    x: i32,
    pair_x: i32,
    lead: Option<bool>,
    items: &[(u8, &str, u8)],
) {
    container(nbt, "Chest", x, items);
    assert_eq!(nbt.pop(), Some(0));
    named_tag(nbt, sculith_nbt::INT_ID, "pairx", &pair_x.to_le_bytes());
    named_tag(nbt, sculith_nbt::INT_ID, "pairz", &0i32.to_le_bytes());
    if let Some(lead) = lead {
        named_tag(nbt, sculith_nbt::BYTE_ID, "pairlead", &[u8::from(lead)]);
    }
    nbt.push(0);
}

fn assert_imported_chest_halves(chunk: &ChunkData) {
    use sculith_data::block_properties::{ChestLikeProperties, ChestType};

    let entities = chunk
        .pending_block_entities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (x, kind, slot, item) in [
        (2, ChestType::Left, 0, "minecraft:diamond"),
        (3, ChestType::Right, 26, "minecraft:gold_ingot"),
    ] {
        assert_eq!(
            chunk
                .section
                .get_block_absolute_y(x, -60, 0)
                .map(|state| ChestLikeProperties::from_state_id(state).r#type),
            Some(kind)
        );
        let entries = entities[&BlockPos::new(x as i32, -60, 0)].get_list("Items");
        assert_eq!(entries.map(<[NbtTag]>::len), Some(1));
        let entry = entries
            .and_then(<[NbtTag]>::first)
            .and_then(NbtTag::extract_compound);
        assert_eq!(entry.and_then(|entry| entry.get_byte("Slot")), Some(slot));
        assert_eq!(entry.and_then(|entry| entry.get_string("id")), Some(item));
    }
}

fn chunk_with_chest_pair_blocks() -> (ChunkData, BlockStateId) {
    use sculith_data::block_properties::{ChestLikeProperties, ChestType, HorizontalFacing};

    let single = ChestLikeProperties {
        facing: HorizontalFacing::North,
        r#type: ChestType::Single,
        waterlogged: false,
    }
    .to_state_id(&Block::CHEST);
    let chunk = ChunkData::empty(0, 0);
    for x in [2, 3] {
        chunk.section.set_block_absolute_y(x, -60, 0, single);
    }
    (chunk, single)
}

#[test]
fn imports_and_exports_bedrock_double_chests_by_physical_half() {
    let terrain = terrain::TerrainRegistry::load().unwrap();
    let items = storage::item_registry();
    let mut raw = Vec::new();
    paired_chest(
        &mut raw,
        3,
        2,
        Some(false),
        &[(26, "minecraft:gold_ingot", 2)],
    );
    paired_chest(&mut raw, 2, 3, Some(true), &[(0, "minecraft:diamond", 3)]);
    let (mut original, single) = chunk_with_chest_pair_blocks();
    let mut stats = ImportStats::default();
    assert!(
        storage::import_record(&raw, &mut original, &terrain, &items, &mut stats, |_| Ok(
            None
        ))
        .unwrap()
    );
    assert_eq!(stats.containers_imported, 2);
    assert_imported_chest_halves(&original);
    let copy =
        ChunkData::internal_from_bytes(&original.internal_to_bytes(), Vector2::new(0, 0)).unwrap();
    let (exported, changed) =
        storage_export::export_record(&raw, &original, &copy, &terrain, &items, false).unwrap();
    assert_eq!(changed.inventories, 0);
    assert_eq!(exported, raw);

    let mut entities = copy.pending_block_entities.lock().unwrap();
    let chest = entities.get_mut(&BlockPos::new(3, -60, 0)).unwrap();
    let mut entry = chest.get_list("Items").unwrap()[0]
        .extract_compound()
        .unwrap()
        .clone();
    entry.put_int("count", 5);
    chest.put_list("Items", vec![NbtTag::Compound(entry)]);
    drop(entities);
    let (exported, changed) =
        storage_export::export_record(&raw, &original, &copy, &terrain, &items, false).unwrap();
    assert_eq!(changed.inventories, 1);
    let (mut exported_chunk, _) = chunk_with_chest_pair_blocks();
    let mut stats = ImportStats::default();
    assert!(
        storage::import_record(
            &exported,
            &mut exported_chunk,
            &terrain,
            &items,
            &mut stats,
            |_| Ok(None)
        )
        .unwrap()
    );
    assert_eq!(
        *exported_chunk.pending_block_entities.lock().unwrap(),
        *copy.pending_block_entities.lock().unwrap()
    );

    let mut invalid = Vec::new();
    paired_chest(
        &mut invalid,
        3,
        2,
        Some(false),
        &[(26, "minecraft:unsupported_fixture_item", 1)],
    );
    paired_chest(
        &mut invalid,
        2,
        3,
        Some(true),
        &[(0, "minecraft:diamond", 3)],
    );
    let (mut rejected, _) = chunk_with_chest_pair_blocks();
    let mut stats = ImportStats::default();
    assert!(
        !storage::import_record(
            &invalid,
            &mut rejected,
            &terrain,
            &items,
            &mut stats,
            |_| Ok(None)
        )
        .unwrap()
    );
    assert_eq!(stats.containers_imported, 0);
    assert!(rejected.pending_block_entities.lock().unwrap().is_empty());
    for x in [2, 3] {
        assert_eq!(
            rejected.section.get_block_absolute_y(x, -60, 0),
            Some(single)
        );
    }
}

#[test]
fn paired_chests_accept_omitted_leads_and_reject_conflicting_flags()
-> Result<(), Box<dyn std::error::Error>> {
    let terrain = terrain::TerrainRegistry::load()?;
    let items = storage::item_registry();
    let directory = tempfile::tempdir()?;
    fs::write(
        directory.path().join(".sculith-bedrock-storage-version"),
        "11\n",
    )?;
    let legacy = storage::read_import_registry(directory.path())?;

    for (lead, registry, accepted) in [
        (None, &items, true),
        (None, &legacy, false),
        (Some(false), &items, false),
        (Some(true), &items, false),
    ] {
        let mut raw = Vec::new();
        paired_chest(&mut raw, 2, 3, lead, &[(0, "minecraft:diamond", 3)]);
        paired_chest(&mut raw, 3, 2, lead, &[(26, "minecraft:gold_ingot", 2)]);
        let (mut chunk, _) = chunk_with_chest_pair_blocks();
        let mut stats = ImportStats::default();
        let imported =
            storage::import_record(&raw, &mut chunk, &terrain, registry, &mut stats, |_| {
                Ok(None)
            })?;
        assert_eq!(imported, accepted);
        if accepted {
            assert_eq!(stats.containers_imported, 2);
            assert_imported_chest_halves(&chunk);
        } else {
            assert_eq!(stats.containers_imported, 0);
        }
    }
    Ok(())
}

#[test]
fn cross_chunk_chests_require_both_halves_and_preserve_legacy_exports() {
    use sculith_data::block_properties::{ChestLikeProperties, ChestType, HorizontalFacing};

    let terrain = terrain::TerrainRegistry::load().unwrap();
    let items = storage::item_registry();
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join(".sculith-bedrock-storage-version"),
        "10\n",
    )
    .unwrap();
    let legacy = storage::read_import_registry(directory.path()).unwrap();

    let single = ChestLikeProperties {
        facing: HorizontalFacing::North,
        r#type: ChestType::Single,
        waterlogged: false,
    }
    .to_state_id(&Block::CHEST);
    let positions = [BlockPos::new(-1, -60, 0), BlockPos::new(0, -60, 0)];
    let records = [
        (&[(0, "minecraft:diamond", 3)][..], true),
        (&[(26, "minecraft:emerald", 5)][..], false),
    ];
    let raw = std::array::from_fn::<_, 2, _>(|index| {
        let mut bytes = Vec::new();
        let (entries, lead) = records[index];
        paired_chest(
            &mut bytes,
            positions[index].0.x,
            positions[1 - index].0.x,
            Some(lead),
            entries,
        );
        bytes
    });
    for index in 0..2 {
        let position = positions[index];
        let local_x = position.0.x.rem_euclid(16) as usize;
        let reader = |other| {
            assert_eq!(other, positions[1 - index]);
            storage::block_entity_at(&raw[1 - index], other).map(|nbt| nbt.map(|nbt| (nbt, single)))
        };
        for (registry, other_state, imports) in [
            (&items, single, true),
            (&items, BlockStateId::AIR, false),
            (&legacy, single, false),
        ] {
            let column = position.chunk_position();
            let mut chunk = ChunkData::empty(column.x, column.y);
            chunk.section.set_block_absolute_y(local_x, -60, 0, single);
            let mut stats = ImportStats::default();
            let complete = storage::import_record(
                &raw[index],
                &mut chunk,
                &terrain,
                registry,
                &mut stats,
                |other| {
                    assert!(
                        !std::ptr::eq(registry, &raw const legacy),
                        "legacy imports must not inspect neighboring records"
                    );
                    reader(other).map(|peer| peer.map(|(record, _)| (record, other_state)))
                },
            )
            .unwrap();
            assert_eq!(complete, imports);
            assert_eq!(stats.containers_imported, usize::from(imports));
            let state = chunk.section.get_block_absolute_y(local_x, -60, 0).unwrap();
            let entities = chunk.pending_block_entities.lock().unwrap();
            if imports {
                assert_eq!(
                    ChestLikeProperties::from_state_id(state).r#type,
                    [ChestType::Left, ChestType::Right][index]
                );
                assert!(entities.contains_key(&position));
                assert_eq!(entities.len(), 1);
            } else {
                assert_eq!(state, single);
                assert!(entities.is_empty());
            }
        }
    }
}

#[test]
fn preserves_valid_slots_without_importing_partial_containers() {
    let mut chunk = ChunkData::empty(-1, 0);
    chunk
        .section
        .set_block_absolute_y(15, -60, 0, Block::CHEST.default_state.id);
    chunk
        .section
        .set_block_absolute_y(14, -60, 0, Block::BARREL.default_state.id);
    chunk
        .section
        .set_block_absolute_y(13, -60, 0, Block::CHEST.default_state.id);
    let mut record = Vec::new();
    container(
        &mut record,
        "Chest",
        -1,
        &[
            (0, "minecraft:iron_ingot", 19),
            (26, "minecraft:diamond", 1),
        ],
    );
    container(
        &mut record,
        "Barrel",
        -2,
        &[(8, "minecraft:apple", 5), (8, "minecraft:apple", 2)],
    );
    container(
        &mut record,
        "Chest",
        -3,
        &[
            (0, "minecraft:apple", 3),
            (1, "minecraft:unmapped_fixture_item", 1),
        ],
    );
    let mut stats = ImportStats::default();
    assert!(
        !storage::import_record(
            &record,
            &mut chunk,
            &terrain::TerrainRegistry::load().unwrap(),
            &storage::item_registry(),
            &mut stats,
            |_| Ok(None),
        )
        .unwrap()
    );
    assert_eq!(
        (stats.containers_imported, stats.block_entities_skipped),
        (1, 2)
    );
    let skipped = &stats.skipped_block_entity_examples[0];
    assert_eq!(skipped.position, Some(BlockPos::new(-2, -60, 0)));
    assert_eq!(skipped.reason, "duplicate slot 8");
    let unmapped = &stats.skipped_block_entity_examples[1];
    assert_eq!(unmapped.position, Some(BlockPos::new(-3, -60, 0)));
    assert!(unmapped.reason.contains("unmapped_fixture_item"));
    let entities = chunk.pending_block_entities.get_mut().unwrap();
    assert_eq!(entities.len(), 1);
    let chest = &entities[&BlockPos::new(-1, -60, 0)];
    assert_eq!(chest.get_string("id"), Some("minecraft:chest"));
    let actual: Vec<_> = chest
        .get_list("Items")
        .unwrap()
        .iter()
        .map(|item| {
            let item = item.extract_compound().unwrap();
            (
                item.get_byte("Slot").unwrap(),
                item.get_string("id").unwrap(),
                item.get_int("count").unwrap(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            (0, "minecraft:iron_ingot", 19),
            (26, "minecraft:diamond", 1)
        ]
    );
}

fn bedrock_storage_item(name: &str, damage: i16) -> NbtCompound {
    let mut entry = NbtCompound::new();
    entry.put_string("Name", format!("minecraft:{name}"));
    entry.put_byte("Count", 1);
    entry.put_short("Damage", damage);
    entry
}

fn round_trip_storage_item(
    source: &NbtCompound,
    terrain: &terrain::TerrainRegistry,
    items: &storage::StorageItemRegistry,
) -> (sculith_data::item_stack::ItemStack, NbtCompound) {
    let stack = storage::convert_stack(source, terrain, items).unwrap();
    let mut saved = NbtCompound::new();
    stack.write_item_stack(&mut saved);
    let decoded = storage::read_sculith_stack(&saved, items).unwrap();
    assert!(stack.are_equal(&decoded));
    let mut exported = storage::new_bedrock_stack(&decoded, items).unwrap();
    exported.put_byte("Count", 1);
    assert!(
        storage::convert_stack(&exported, terrain, items)
            .unwrap()
            .are_equal(&decoded)
    );
    (decoded, exported)
}

#[test]
fn storage_armor_appearance_round_trips_and_respects_import_versions() {
    use sculith_data::{
        data_component_impl::{DyedColorImpl, TrimImpl},
        trim_material::TrimMaterial,
        trim_pattern::TrimPattern,
    };

    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join(".sculith-bedrock-storage-version");
    let terrain = terrain::TerrainRegistry::load().unwrap();
    let current = storage::item_registry();
    let mut dye = NbtCompound::new();
    dye.put_int("customColor", -0x00ed_cbaa);
    let mut dyed = bedrock_storage_item("leather_chestplate", 0);
    dyed.put_compound("tag", dye.clone());
    let (decoded, exported) = round_trip_storage_item(&dyed, &terrain, &current);
    assert_eq!(
        decoded.get_data_component::<DyedColorImpl>().unwrap().rgb,
        0x0012_3456
    );
    assert_eq!(exported.get_compound("tag"), Some(&dye));

    let mut trim = NbtCompound::new();
    trim.put_string("Pattern", "spire".into());
    trim.put_string("Material", "amethyst".into());
    let mut tag = NbtCompound::new();
    tag.put_compound("Trim", trim.clone());
    let mut trimmed = bedrock_storage_item("diamond_chestplate", 0);
    trimmed.put_compound("tag", tag.clone());
    let (decoded, exported) = round_trip_storage_item(&trimmed, &terrain, &current);
    assert_eq!(
        decoded.get_data_component::<TrimImpl>(),
        Some(&TrimImpl::new(TrimMaterial::Amethyst, TrimPattern::Spire))
    );
    assert_eq!(exported.get_compound("tag"), Some(&tag));

    for version in [b"6\n", b"7\n", b"8\n"] {
        std::fs::write(&marker, version).unwrap();
        let older = storage::read_import_registry(directory.path()).unwrap();
        assert!(storage::convert_stack(&dyed, &terrain, &older).is_err());
        assert!(storage::convert_stack(&trimmed, &terrain, &older).is_err());
        assert!(storage::new_bedrock_stack(&decoded, &older).is_err());
    }

    trim.put_string("Material", "mod:unknown".into());
    tag.put_compound("Trim", trim);
    trimmed.put_compound("tag", tag);
    assert!(storage::convert_stack(&trimmed, &terrain, &current).is_err());
    dye.put_int("customColor", 0x0012_3456);
    dyed.put_compound("tag", dye);
    assert!(storage::convert_stack(&dyed, &terrain, &current).is_err());
}

#[test]
fn storage_restores_text_and_durability_version_gates() {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join(".sculith-bedrock-storage-version");
    let terrain = terrain::TerrainRegistry::load().unwrap();
    let mut sword = bedrock_storage_item("iron_sword", 0);
    let mut display = NbtCompound::new();
    display.put_string("Name", "은빛 검".into());
    display.put_list("Lore", vec![NbtTag::String("첫 번째 줄".into())]);
    let mut tag = NbtCompound::new();
    tag.put_compound("display", display);
    sword.put_compound("tag", tag.clone());

    std::fs::write(&marker, b"6\n").unwrap();
    let v6 = storage::read_import_registry(directory.path()).unwrap();
    assert!(storage::convert_stack(&sword, &terrain, &v6).is_err());
    std::fs::write(&marker, b"7\n").unwrap();
    let v7 = storage::read_import_registry(directory.path()).unwrap();
    let (decoded, exported) = round_trip_storage_item(&sword, &terrain, &v7);
    assert_eq!(decoded.get_hover_name(), "은빛 검");
    assert_eq!(exported.get_compound("tag"), Some(&tag));

    tag.put_int("Damage", 150);
    sword.put_compound("tag", tag.clone());
    assert!(storage::convert_stack(&sword, &terrain, &v7).is_err());
    std::fs::write(&marker, b"8\n").unwrap();
    let v8 = storage::read_import_registry(directory.path()).unwrap();
    let (decoded, exported) = round_trip_storage_item(&sword, &terrain, &v8);
    assert_eq!(decoded.get_damage(), 150);
    assert_eq!(exported.get_short("Damage"), Some(0));
    assert_eq!(exported.get_compound("tag"), Some(&tag));
}

#[test]
fn freezing_items_require_an_import_that_preserved_these_variants()
-> Result<(), Box<dyn std::error::Error>> {
    use sculith_data::{data_component_impl::PotionContentsImpl, item::Item, potion::Potion};

    let directory = tempfile::tempdir()?;
    let marker = directory.path().join(".sculith-bedrock-storage-version");
    std::fs::write(&marker, b"14\n")?;
    let previous = storage::read_import_registry(directory.path())?;
    assert!(previous.supports_spawner_state());
    storage::write_item_version(directory.path())?;
    let current = storage::read_import_registry(directory.path())?;
    let terrain = terrain::TerrainRegistry::load()?;

    for name in ["potion", "splash_potion", "lingering_potion", "arrow"] {
        let offset = i16::from(name == "arrow");
        // Infested is the last shared variant in older Bedrock imports.
        let old = bedrock_storage_item(name, 46 + offset);
        let (existing, _) = round_trip_storage_item(&old, &terrain, &previous);
        assert!(storage::convert_stack(&old, &terrain, &current)?.are_equal(&existing));

        for (damage, potion) in [(47, &Potion::FREEZING), (48, &Potion::LONG_FREEZING)] {
            let source = bedrock_storage_item(name, damage + offset);
            assert!(storage::convert_stack(&source, &terrain, &previous).is_err());
            let (stack, exported) = round_trip_storage_item(&source, &terrain, &current);
            let contents = stack
                .get_data_component::<PotionContentsImpl>()
                .ok_or("missing Freezing potion data")?;
            assert_eq!(contents.potion_id, Some(i32::from(potion.id)));
            if name == "arrow" {
                assert_eq!(stack.item, &Item::TIPPED_ARROW);
            }
            assert_eq!(exported.get_short("Damage"), Some(damage + offset));

            let mut saved = NbtCompound::new();
            stack.write_item_stack(&mut saved);
            assert!(storage::read_sculith_stack(&saved, &previous).is_err());
            assert!(storage::new_bedrock_stack(&stack, &previous).is_err());
        }
        let unknown = bedrock_storage_item(name, 49 + offset);
        assert!(storage::convert_stack(&unknown, &terrain, &current).is_err());
    }
    Ok(())
}

#[test]
fn storage_item_versions_guard_potion_and_enchantment_round_trips() {
    use sculith_data::{
        Enchantment,
        data_component_impl::{EnchantmentsImpl, PotionContentsImpl, StoredEnchantmentsImpl},
        potion::Potion,
    };

    let directory = tempfile::tempdir().unwrap();
    let legacy = storage::read_import_registry(directory.path()).unwrap();
    std::fs::write(
        directory.path().join(".sculith-bedrock-storage-version"),
        b"2\n",
    )
    .unwrap();
    let version_two = storage::read_import_registry(directory.path()).unwrap();
    storage::write_item_version(directory.path()).unwrap();
    let items = storage::read_import_registry(directory.path()).unwrap();
    let terrain = terrain::TerrainRegistry::load().unwrap();
    for (name, aux, potion) in [
        ("potion", 0, &Potion::WATER),
        ("splash_potion", 16, &Potion::STRONG_SWIFTNESS),
        ("lingering_potion", 46, &Potion::INFESTED),
    ] {
        let source = bedrock_storage_item(name, aux);
        assert!(storage::convert_stack(&source, &terrain, &legacy).is_err());
        let (decoded, exported) = round_trip_storage_item(&source, &terrain, &items);
        assert!(
            storage::convert_stack(&source, &terrain, &version_two)
                .unwrap()
                .are_equal(&decoded)
        );
        let contents = decoded.get_data_component::<PotionContentsImpl>().unwrap();
        assert_eq!(contents.potion_id, Some(i32::from(potion.id)));
        assert_eq!(exported.get_short("Damage"), Some(aux));
    }
    for aux in [2, 49] {
        assert!(
            storage::convert_stack(&bedrock_storage_item("potion", aux), &terrain, &items).is_err()
        );
    }

    let enchantment = |id, level| {
        let mut tag = NbtCompound::new();
        tag.put_short("id", id);
        tag.put_short("lvl", level);
        NbtTag::Compound(tag)
    };
    let mut gear = bedrock_storage_item("diamond_chestplate", 0);
    let mut tag = NbtCompound::new();
    tag.put_list("ench", vec![enchantment(17, 3), enchantment(0, 4)]);
    gear.put_compound("tag", tag);
    let (decoded, _) = round_trip_storage_item(&gear, &terrain, &items);
    let entries = &decoded
        .get_data_component::<EnchantmentsImpl>()
        .unwrap()
        .enchantment;
    assert!(entries.contains(&(&Enchantment::PROTECTION, 4)));
    assert!(entries.contains(&(&Enchantment::UNBREAKING, 3)));
    assert!(storage::convert_stack(&gear, &terrain, &legacy).is_err());

    let mut book = bedrock_storage_item("enchanted_book", 0);
    let mut tag = NbtCompound::new();
    tag.put_list("ench", vec![enchantment(26, 1)]);
    book.put_compound("tag", tag);
    let (decoded, _) = round_trip_storage_item(&book, &terrain, &items);
    let stored = &decoded
        .get_data_component::<StoredEnchantmentsImpl>()
        .unwrap()
        .enchantment;
    assert_eq!(stored.len(), 1);
    assert!(stored.contains(&(&Enchantment::MENDING, 1)));
}

#[test]
fn storage_decay_stays_out_of_older_exports() {
    let directory = tempfile::tempdir().unwrap();
    let legacy = storage::read_import_registry(directory.path()).unwrap();
    std::fs::write(
        directory.path().join(".sculith-bedrock-storage-version"),
        b"2\n",
    )
    .unwrap();
    let version_two = storage::read_import_registry(directory.path()).unwrap();
    storage::write_item_version(directory.path()).unwrap();
    let items = storage::read_import_registry(directory.path()).unwrap();
    let terrain = terrain::TerrainRegistry::load().unwrap();
    let decay = bedrock_storage_item("potion", 36);
    assert!(storage::convert_stack(&decay, &terrain, &legacy).is_err());
    assert!(storage::convert_stack(&decay, &terrain, &version_two).is_err());
    let (decoded, exported) = round_trip_storage_item(&decay, &terrain, &items);
    assert_eq!(exported.get_short("Damage"), Some(36));

    let mut saved = NbtCompound::new();
    decoded.write_item_stack(&mut saved);
    assert!(storage::read_sculith_stack(&saved, &version_two).is_err());
    let mut components = saved.get_compound("components").unwrap().clone();
    let mut potion = components
        .get_compound("minecraft:potion_contents")
        .unwrap()
        .clone();
    let mut effect = potion.get_list("custom_effects").unwrap()[0]
        .extract_compound()
        .unwrap()
        .clone();
    effect.put_int("unknown_effect_field", 1);
    potion.put_list("custom_effects", vec![NbtTag::Compound(effect)]);
    components.put_compound("minecraft:potion_contents", potion);
    saved.put_compound("components", components);
    assert!(storage::read_sculith_stack(&saved, &items).is_err());
}

#[test]
fn storage_tipped_arrows_keep_native_variants_and_original_export_scope() {
    use sculith_data::item::Item;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join(".sculith-bedrock-storage-version"),
        b"3\n",
    )
    .unwrap();
    let earlier = storage::read_import_registry(directory.path()).unwrap();
    storage::write_item_version(directory.path()).unwrap();
    let items = storage::read_import_registry(directory.path()).unwrap();
    let terrain = terrain::TerrainRegistry::load().unwrap();

    for aux in [15, 26, 37, 47] {
        let source = bedrock_storage_item("arrow", aux);
        assert!(storage::convert_stack(&source, &terrain, &earlier).is_err());
        let (tipped, encoded) = round_trip_storage_item(&source, &terrain, &items);
        assert_eq!(tipped.item, &Item::TIPPED_ARROW);
        assert_eq!(encoded.get_short("Damage"), Some(aux));
        let mut saved = NbtCompound::new();
        tipped.write_item_stack(&mut saved);
        assert!(storage::read_sculith_stack(&saved, &earlier).is_err());
    }
    let source = bedrock_storage_item("arrow", 0);
    let (ordinary, encoded) = round_trip_storage_item(&source, &terrain, &items);
    assert_eq!(ordinary.item, &Item::ARROW);
    assert_eq!(encoded.get_short("Damage"), Some(0));
    let decay = bedrock_storage_item("potion", 36);
    assert!(storage::convert_stack(&decay, &terrain, &earlier).is_ok());
}

#[test]
fn storage_thrown_decay_keeps_older_template_rules() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join(".sculith-bedrock-storage-version"),
        b"4\n",
    )
    .unwrap();
    let earlier = storage::read_import_registry(directory.path()).unwrap();
    storage::write_item_version(directory.path()).unwrap();
    let items = storage::read_import_registry(directory.path()).unwrap();
    let terrain = terrain::TerrainRegistry::load().unwrap();
    for item in ["splash_potion", "lingering_potion"] {
        let source = bedrock_storage_item(item, 36);
        assert!(storage::convert_stack(&source, &terrain, &earlier).is_err());
        let (decoded, encoded) = round_trip_storage_item(&source, &terrain, &items);
        assert_eq!(decoded.item.registry_key, item);
        assert_eq!(encoded.get_short("Damage"), Some(36));
        let mut saved = NbtCompound::new();
        decoded.write_item_stack(&mut saved);
        assert!(storage::read_sculith_stack(&saved, &earlier).is_err());
    }
    assert!(
        storage::convert_stack(&bedrock_storage_item("potion", 36), &terrain, &earlier).is_ok()
    );
    assert!(storage::convert_stack(&bedrock_storage_item("arrow", 37), &terrain, &earlier).is_ok());
}

#[test]
fn named_storage_preserves_legacy_export_scope_and_checks_java_name_length() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join(".sculith-bedrock-storage-version"),
        b"5\n",
    )
    .unwrap();
    let earlier = storage::read_import_registry(directory.path()).unwrap();
    let current = storage::item_registry();
    let terrain = terrain::TerrainRegistry::load().unwrap();
    let mut chunk = ChunkData::empty(-1, 0);
    chunk
        .section
        .set_block_absolute_y(15, -60, 0, Block::BARREL.default_state.id);
    let shared = ChunkData::empty(-1, 0);
    shared
        .section
        .set_block_absolute_y(15, -60, 0, Block::BARREL.default_state.id);
    let mut unnamed = Vec::new();
    container(&mut unnamed, "Barrel", -1, &[]);
    assert_eq!(unnamed.pop(), Some(sculith_nbt::END_ID));
    let too_long = "🌍".repeat(11_000);
    for (items, name, expected) in [
        (
            &earlier,
            "Guild reserves",
            "unsupported container field \"CustomName\"",
        ),
        (
            &current,
            too_long.as_str(),
            "container name is too long for Java NBT",
        ),
    ] {
        let mut raw = unnamed.clone();
        string_tag(&mut raw, "CustomName", name);
        raw.push(sculith_nbt::END_ID);
        let mut stats = ImportStats::default();
        assert!(
            !storage::import_record(&raw, &mut chunk, &terrain, items, &mut stats, |_| Ok(None))
                .unwrap()
        );
        assert_eq!(stats.skipped_block_entity_examples[0].reason, expected);
        let (exported, edited) =
            storage_export::export_record(&raw, &chunk, &shared, &terrain, items, false).unwrap();
        assert_eq!((exported, edited.inventories), (raw, 0));
    }
}

#[test]
fn storage_export_replaces_slots_and_keeps_unsupported_compound_bytes() {
    let pos = BlockPos::new(-1, -60, 0);
    let mut raw = Vec::new();
    container(&mut raw, "Chest", -1, &[(0, "minecraft:iron_ingot", 19)]);
    assert_eq!(raw.pop(), Some(sculith_nbt::END_ID));
    string_tag(&mut raw, "CustomName", "길드 창고");
    raw.push(sculith_nbt::END_ID);
    let boundary = raw.len();
    container(&mut raw, "Furnace", -2, &[]);
    let terrain = terrain::TerrainRegistry::load().unwrap();
    let items = storage::item_registry();
    let mut original = ChunkData::empty(-1, 0);
    original
        .section
        .set_block_absolute_y(15, -60, 0, Block::CHEST.default_state.id);
    storage::import_record(
        &raw,
        &mut original,
        &terrain,
        &items,
        &mut ImportStats::default(),
        |_| Ok(None),
    )
    .unwrap();

    let mut shared = ChunkData::empty(-1, 0);
    shared
        .section
        .set_block_absolute_y(15, -60, 0, Block::CHEST.default_state.id);
    let mut entity = original.pending_block_entities.get_mut().unwrap()[&pos].clone();
    assert_eq!(entity.get_string("CustomName"), Some("길드 창고"));
    let mut entry = sculith_nbt::compound::NbtCompound::new();
    entry.put_byte("Slot", 8);
    entry.put_string("id", "minecraft:diamond".into());
    entry.put_int("count", 3);
    entity.put_list("Items", vec![sculith_nbt::tag::NbtTag::Compound(entry)]);
    shared
        .pending_block_entities
        .get_mut()
        .unwrap()
        .insert(pos, entity);

    let (exported, edited) =
        storage_export::export_record(&raw, &original, &shared, &terrain, &items, false).unwrap();
    assert_eq!(edited.inventories, 1);
    assert!(exported.ends_with(&raw[boundary..]));
    let mut reader = NbtReadHelperBedrockDisk::new(Cursor::new(exported.as_slice()));
    let chest = Nbt::read(&mut reader).unwrap();
    assert_eq!(chest.get_string("CustomName"), Some("길드 창고"));
    let stacks = chest.get_list("Items").unwrap();
    assert_eq!(stacks.len(), 1);
    let stack = stacks[0].extract_compound().unwrap();
    assert_eq!(stack.get_string("Name"), Some("minecraft:diamond"));
    assert_eq!(stack.get_byte("Slot"), Some(8));
    assert_eq!(stack.get_byte("Count"), Some(3));
    assert_eq!(stack.get_short("Damage"), Some(0));
    assert_eq!(
        Nbt::read(&mut reader).unwrap().get_string("id"),
        Some("Furnace")
    );

    shared
        .pending_block_entities
        .get_mut()
        .unwrap()
        .get_mut(&pos)
        .unwrap()
        .put_string("CustomName", "New name".into());
    let error = storage_export::export_record(&raw, &original, &shared, &terrain, &items, false)
        .unwrap_err();
    assert!(error.to_string().contains("container name changed"));
}

#[test]
fn exports_spawner_settings_only_when_selected() -> Result<(), Box<dyn std::error::Error>> {
    let terrain = terrain::TerrainRegistry::load()?;
    let items = storage::item_registry();
    let position = BlockPos::new(1, -60, 0);
    let mut native = NbtCompound::new();
    native.put_string("id", spawners::BEDROCK_ID.into());
    native.put_string("EntityIdentifier", "minecraft:spider".into());
    native.put_int("x", position.0.x);
    native.put_int("y", position.0.y);
    native.put_int("z", position.0.z);
    for (field, value) in [
        ("Delay", -1),
        ("MinSpawnDelay", 200),
        ("MaxSpawnDelay", 800),
        ("SpawnCount", 4),
        ("SpawnRange", 4),
        ("MaxNearbyEntities", 6),
        ("RequiredPlayerRange", 16),
    ] {
        native.put_short(field, value);
    }
    let mut raw = Vec::new();
    Nbt::from(native.clone()).write_to_writer_bedrock_disk(&mut raw)?;
    let boundary = raw.len();
    container(&mut raw, "Furnace", 2, &[]);
    let mut original = ChunkData::empty(0, 0);
    original
        .section
        .set_block_absolute_y(1, -60, 0, Block::SPAWNER.default_state.id);
    original
        .pending_block_entities
        .get_mut()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(position, spawners::import(&native, position)?);

    let mut shared =
        ChunkData::internal_from_bytes(&original.internal_to_bytes(), position.chunk_position())?;
    shared
        .pending_block_entities
        .get_mut()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_mut(&position)
        .ok_or("missing saved spawner")?
        .put_short("SpawnCount", 2);

    let (untouched, edits) =
        storage_export::export_record(&raw, &original, &shared, &terrain, &items, false)?;
    assert_eq!(untouched, raw);
    assert_eq!((edits.inventories, edits.spawners), (0, 0));

    let (updated, edits) =
        storage_export::export_record(&raw, &original, &shared, &terrain, &items, true)?;
    assert_eq!((edits.inventories, edits.spawners), (0, 1));
    native.put_short("SpawnCount", 2);
    let mut reader = NbtReadHelperBedrockDisk::new(Cursor::new(updated.as_slice()));
    assert_eq!(Nbt::read(&mut reader)?.root_tag, native);
    let suffix = reader.reader().position() as usize;
    assert_eq!(updated[suffix..], raw[boundary..]);

    shared
        .section
        .set_block_absolute_y(1, -60, 0, Block::AIR.default_state.id);
    let error = storage_export::export_record(&raw, &original, &shared, &terrain, &items, true)
        .unwrap_err();
    assert!(error.to_string().contains("Sculith spawner at"));
    Ok(())
}

fn write_storage_column(db: &DB, position: BlockPos, id: i32, count: u8) -> Vec<u8> {
    let mut key = position.0.x.div_euclid(16).to_le_bytes().to_vec();
    key.extend_from_slice(&position.0.z.div_euclid(16).to_le_bytes());
    if id != 0 {
        key.extend_from_slice(&id.to_le_bytes());
    }
    key.push(VERSION);
    db.put(&key, &[CHUNK_VERSION]).unwrap();
    let tag = key.len() - 1;
    let dimension = SavedDimension::from_disk(id).unwrap();
    key[tag] = BIOMES;
    let mut biomes = vec![0; 512];
    biomes.push(1);
    biomes.extend_from_slice(&u32::from(Biome::PLAINS.be_network_id).to_le_bytes());
    biomes.extend(std::iter::repeat_n(0xff, dimension.disk_sections() - 1));
    db.put(&key, &biomes).unwrap();
    let height = position.0.y.div_euclid(16) as u8;
    key[tag] = SUBCHUNK;
    key.push(height);
    let mut states = Vec::new();
    named_tag(
        &mut states,
        sculith_nbt::INT_ID,
        "facing_direction",
        &2i32.to_le_bytes(),
    );
    named_tag(&mut states, sculith_nbt::BYTE_ID, "open_bit", &[0]);
    states.push(END_ID);
    let mut section = vec![9, 1, height, 0];
    block_entry(&mut section, "minecraft:barrel", &states);
    db.put(&key, &section).unwrap();
    key.pop();
    key[tag] = BLOCK_ENTITY;
    let mut record = Vec::new();
    container_at(
        &mut record,
        "Barrel",
        position,
        &[(4, "minecraft:iron_ingot", count)],
    );
    db.put(&key, &record).unwrap();
    key
}

fn write_cooking_template(
    template: &Path,
    kind: &str,
    block: &str,
    input: &str,
) -> Result<(Vec<u8>, Vec<u8>), Error> {
    write_world(template, false, FLAT_LAYERS);
    let db = DB::open(template.join("db"), bedrock_db_options())?;
    let mut key = (-1i32).to_le_bytes().to_vec();
    key.extend_from_slice(&0i32.to_le_bytes());
    key.extend_from_slice(&[SUBCHUNK, (-4i8).cast_unsigned()]);
    let mut states = Vec::new();
    string_tag(&mut states, "minecraft:cardinal_direction", "north");
    states.push(END_ID);
    let mut section = vec![9, 1, (-4i8).cast_unsigned(), 0];
    block_entry(&mut section, block, &states);
    db.put(&key, &section)?;
    key.pop();
    key[8] = BLOCK_ENTITY;
    let mut native = Vec::new();
    container(&mut native, kind, -1, &[(0, input, 4)]);
    assert_eq!(native.pop(), Some(END_ID));
    for (name, value) in [("BurnDuration", 800i16), ("BurnTime", 0), ("CookTime", 0)] {
        named_tag(
            &mut native,
            sculith_nbt::SHORT_ID,
            name,
            &value.to_le_bytes(),
        );
    }
    // Dragonfly uses a short for experience. Stock Bedrock uses an int.
    if kind == "Smoker" {
        named_tag(&mut native, sculith_nbt::SHORT_ID, "StoredXPInt", &[0; 2]);
    } else {
        named_tag(&mut native, sculith_nbt::INT_ID, "StoredXPInt", &[0; 4]);
    }
    native.push(END_ID);
    db.put(&key, &native)?;
    db.close()?;
    Ok((key, native))
}

fn assert_cooking_export_slots(
    record: &[u8],
    position: BlockPos,
    stacks: &[(i8, &str, i32)],
) -> Result<(), Box<dyn std::error::Error>> {
    let saved = storage::block_entity_at(record, position)?.ok_or("missing exported cooker")?;
    assert_eq!(saved.get_short("BurnDuration"), Some(800));
    assert_eq!(saved.get_short("BurnTime"), Some(0));
    assert_eq!(saved.get_short("CookTime"), Some(0));
    let exported_items = saved.get_list("Items").ok_or("missing exported items")?;
    assert_eq!(exported_items.len(), stacks.len());
    for (tag, &(slot, item, count)) in exported_items.iter().zip(stacks) {
        let stack = tag.extract_compound().ok_or("invalid exported stack")?;
        assert_eq!(stack.get_byte("Slot"), Some(slot));
        assert_eq!(stack.get_string("Name"), Some(item));
        assert_eq!(stack.get_byte("Count").map(i32::from), Some(count));
    }
    Ok(())
}

fn set_cooking_test_slots(entity: &mut NbtCompound, stacks: &[(i8, &str, i32)]) {
    let entries = stacks
        .iter()
        .map(|&(slot, item, count)| {
            let mut entry = NbtCompound::new();
            entry.put_byte("Slot", slot);
            entry.put_string("id", item.to_owned());
            entry.put_int("count", count);
            NbtTag::Compound(entry)
        })
        .collect();
    entity.put_list("Items", entries);
}

fn cooking_test_entity(
    chunk: &mut ChunkData,
    position: BlockPos,
) -> Result<&mut NbtCompound, &'static str> {
    chunk
        .pending_block_entities
        .get_mut()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_mut(&position)
        .ok_or("missing imported cooker")
}

#[test]
fn cooking_inventory_export_requires_a_current_import_and_idle_timers()
-> Result<(), Box<dyn std::error::Error>> {
    for (kind, block, input, output, total) in [
        ("Furnace", "furnace", "raw_iron", "iron_ingot", 200),
        (
            "BlastFurnace",
            "blast_furnace",
            "raw_gold",
            "gold_ingot",
            100,
        ),
        ("Smoker", "smoker", "beef", "cooked_beef", 100),
    ] {
        let directory = tempfile::tempdir()?;
        let template = directory.path().join("bedrock");
        let shared = directory.path().join("sculith");
        let position = BlockPos::new(-1, -60, 0);
        let chunk_pos = position.chunk_position();
        let region_pos = region_of(chunk_pos);
        let input = format!("minecraft:{input}");
        let output = format!("minecraft:{output}");
        let (key, native) =
            write_cooking_template(&template, kind, &format!("minecraft:{block}"), &input)?;
        let read_record = |world: &Path| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
            let db = DB::open(world.join("db"), bedrock_db_options())?;
            let record = db.try_get(&key)?.ok_or("missing exported record")?;
            db.close()?;
            Ok(record)
        };
        let template_before = snapshot(&template);
        assert_eq!(import_terrain(&template, &shared)?.containers_imported, 1);
        let marker = shared.join(".sculith-bedrock-storage-version");
        assert_eq!(fs::read(&marker)?, b"15\n");

        let region_path = shared
            .join("region")
            .join(AnvilRegion::file_name(region_pos));
        let mut region = AnvilRegion::open(&region_path, region_pos)?;
        let index = region_chunk_index(chunk_pos);
        let data = AnvilRegion::decode_chunk(region.read_chunk(index)?.ok_or("missing chunk")?)?;
        let mut chunk = ChunkData::internal_from_bytes(&data, chunk_pos)?;
        let mut write_chunk = |chunk: &ChunkData| -> Result<(), Box<dyn std::error::Error>> {
            let encoded =
                AnvilRegion::encode_chunk(chunk.internal_to_bytes(), &AnvilChunkConfig::default())?;
            region.stage_chunk(index, encoded);
            region.flush(true)?;
            Ok(())
        };
        let entity = cooking_test_entity(&mut chunk, position)?;
        assert_eq!(entity.get_short("cooking_total_time"), Some(total));
        let stacks = [
            (0, input.as_str(), 2),
            (1, "minecraft:coal", 1),
            (2, output.as_str(), 3),
        ];
        set_cooking_test_slots(entity, &stacks);
        write_chunk(&chunk)?;

        let shared_before = snapshot(&shared);
        let exported = directory.path().join("exported");
        let stats = export_storage(&template, &shared, &exported)?;
        assert_eq!(
            (stats.containers_checked, stats.inventories_updated),
            (1, 1)
        );
        assert_eq!(snapshot(&shared), shared_before);
        assert_cooking_export_slots(&read_record(&exported)?, position, &stacks)?;
        assert_eq!(
            import_terrain(&exported, &directory.path().join("reimported"))?.containers_imported,
            1
        );

        fs::write(&marker, b"12\n")?;
        let legacy = directory.path().join("legacy");
        let stats = export_world(
            &template,
            &shared,
            &legacy,
            StorageExportOptions {
                include_world_state: true,
                ..StorageExportOptions::default()
            },
        )?;
        assert_eq!(stats.storage.containers_checked, 0);
        assert_eq!(read_record(&legacy)?, native);

        fs::write(&marker, b"13\n")?;
        cooking_test_entity(&mut chunk, position)?.put_short("cooking_time_spent", 1);
        write_chunk(&chunk)?;
        let rejected = directory.path().join("rejected");
        let Err(error) = export_storage(&template, &shared, &rejected) else {
            return Err("export accepted changed cooking timers".into());
        };
        assert!(error.to_string().contains("cooking timers changed"));
        assert!(!rejected.exists());
        assert_eq!(snapshot(&template), template_before);
    }
    Ok(())
}

#[test]
fn storage_export_routes_same_coordinates_to_each_dimension() {
    use crate::chunk::io::converter::convert_world;
    use sculith_config::chunk::ChunkConfig;

    let directory = tempfile::tempdir().unwrap();
    let template = directory.path().join("bedrock");
    let shared = directory.path().join("sculith");
    let position = BlockPos::new(-1, 0, 0);
    let chunk_pos = Vector2::new(-1, 0);
    let region_pos = region_of(chunk_pos);
    write_world(&template, false, FLAT_LAYERS);
    let database = DB::open(template.join("db"), Options::default()).unwrap();
    let records = [(0, 1), (1, 2), (2, 3)]
        .map(|(id, count)| write_storage_column(&database, position, id, count));
    database.close().unwrap();
    let before = snapshot(&template);
    assert_eq!(
        import_terrain(&template, &shared)
            .unwrap()
            .containers_imported,
        3
    );
    for (id, dimension) in [
        SavedDimension::Overworld,
        SavedDimension::Nether,
        SavedDimension::End,
    ]
    .into_iter()
    .enumerate()
    {
        let folder = LevelFolder::for_dimension(shared.clone(), &dimension.target());
        let path = folder
            .region_folder
            .join(AnvilRegion::file_name(region_pos));
        let mut region = AnvilRegion::open(&path, region_pos).unwrap();
        let index = region_chunk_index(chunk_pos);
        let raw = region.read_chunk(index).unwrap().unwrap();
        let bytes = AnvilRegion::decode_chunk(raw).unwrap();
        let mut chunk = ChunkData::internal_from_bytes(&bytes, chunk_pos).unwrap();
        let entity = chunk
            .pending_block_entities
            .get_mut()
            .unwrap()
            .get_mut(&position)
            .unwrap();
        let mut item = entity.get_list("Items").unwrap()[0]
            .extract_compound()
            .unwrap()
            .clone();
        item.put_int("count", 10 + id as i32);
        entity.put_list("Items", vec![sculith_nbt::tag::NbtTag::Compound(item)]);
        let encoded =
            AnvilRegion::encode_chunk(chunk.internal_to_bytes(), &AnvilChunkConfig::default())
                .unwrap();
        region.stage_chunk(index, encoded);
        region.flush(true).unwrap();
    }
    for (name, format) in [
        ("anvil", ChunkConfig::Anvil(AnvilChunkConfig::default())),
        ("pump", ChunkConfig::Pump),
        ("linear", ChunkConfig::Linear),
    ] {
        convert_world(&shared, &format, true).unwrap();
        let shared_before = snapshot(&shared);
        let exported = directory.path().join(name);
        let stats = storage_export::export_storage(&template, &shared, &exported).unwrap();
        assert_eq!(
            (stats.containers_checked, stats.inventories_updated),
            (3, 3)
        );
        assert_eq!(snapshot(&template), before);
        assert_eq!(snapshot(&shared), shared_before);
        let database = DB::open(exported.join("db"), bedrock_db_options()).unwrap();
        for (id, key) in records.iter().enumerate() {
            let data = database.try_get(key).unwrap().unwrap();
            let mut reader = NbtReadHelperBedrockDisk::new(Cursor::new(data));
            let barrel = Nbt::read(&mut reader).unwrap();
            let item = barrel.get_list("Items").unwrap()[0]
                .extract_compound()
                .unwrap();
            assert_eq!(item.get_byte("Slot"), Some(4));
            assert_eq!(item.get_byte("Count"), Some(10 + id as i8));
        }
    }
}

#[test]
fn converts_a_saved_column_without_writing_to_the_source() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("bedrock");
    let destination = directory.path().join("java");
    write_world(&source, false, FLAT_LAYERS);
    let before = snapshot(&source);
    let stats = import_terrain(&source, &destination).unwrap();
    assert_eq!((stats.chunks, stats.regions), (1, 1));
    assert_eq!(snapshot(&source), before);

    let pos = Vector2::new(-1, 0);
    let region_pos = region_of(pos);
    let region = AnvilRegion::open(
        &destination
            .join("region")
            .join(AnvilRegion::file_name(region_pos)),
        region_pos,
    )
    .unwrap();
    let chunk_bytes =
        AnvilRegion::decode_chunk(region.read_chunk(region_chunk_index(pos)).unwrap().unwrap())
            .unwrap();
    let chunk = ChunkData::internal_from_bytes(&chunk_bytes, pos).unwrap();
    assert_eq!(
        chunk.section.get_block_absolute_y(13, -60, 3),
        Some(Block::DIAMOND_BLOCK.default_state.id)
    );
    assert_eq!(
        chunk.section.get_block_absolute_y(13, -59, 3),
        Some(Block::WATER.default_state.id)
    );
    assert_eq!(
        chunk.section.get_block_absolute_y(3, -60, 13),
        Some(BlockStateId::AIR)
    );
    assert_eq!(
        chunk.section.get_rough_biome_absolute_y(13, -60, 3),
        Some(Biome::PLAINS.id)
    );
    let info = AnvilLevelInfo.read_world_info(&destination).unwrap();
    assert_eq!(info.world_gen_settings.seed, -764);
    assert_eq!((info.spawn_x, info.spawn_y, info.spawn_z), (-3, -59, 3));
    let flat = info.world_gen_settings.dimensions[OVERWORLD.minecraft_name]
        .generator
        .settings
        .as_ref()
        .and_then(GeneratorSettings::as_flat_settings)
        .unwrap();
    assert_eq!(
        flat.layers,
        [FlatPresetLayer {
            block: "minecraft:stone".to_owned(),
            height: 3
        }]
    );
    let error = import_terrain(&source, &destination).unwrap_err();
    assert!(error.to_string().contains("destination already exists"));
}

#[test]
fn exports_native_block_changes_and_keeps_the_template_copy_safe() {
    let folder = tempfile::tempdir().unwrap();
    let template = folder.path().join("bedrock");
    let shared = folder.path().join("sculith");
    let output = folder.path().join("exported");
    write_world(&template, false, FLAT_LAYERS);
    let template_before = snapshot(&template);
    import_terrain(&template, &shared).unwrap();

    let pos = Vector2::new(-1, 0);
    let region_pos = region_of(pos);
    let index = region_chunk_index(pos);
    let mut region = AnvilRegion::open(
        &shared
            .join("region")
            .join(AnvilRegion::file_name(region_pos)),
        region_pos,
    )
    .unwrap();
    let chunk = ChunkData::internal_from_bytes(
        &AnvilRegion::decode_chunk(region.read_chunk(index).unwrap().unwrap()).unwrap(),
        pos,
    )
    .unwrap();
    let mut update = |state: BlockStateId| {
        chunk.section.set_block_absolute_y(5, 70, 11, state);
        let raw =
            AnvilRegion::encode_chunk(chunk.internal_to_bytes(), &AnvilChunkConfig::default())
                .unwrap();
        region.stage_chunk(index, raw);
        region.flush(true).unwrap();
    };
    update(Block::STONE.default_state.id);
    let shared_before = snapshot(&shared);
    let report = export_world_edits(&template, &shared, &output).unwrap();
    assert_eq!(report.block_columns_updated, 1);
    assert_eq!(report.storage.containers_checked, 0);
    let db = DB::open(output.join("db"), bedrock_db_options()).unwrap();
    let registry = terrain::TerrainRegistry::load().unwrap();
    let mut key = [0; 14];
    let tag = SavedDimension::Overworld.write_column_prefix(pos, &mut key);
    key[tag] = SUBCHUNK;
    key[tag + 1] = 4;
    let raw = db.try_get(&key[..tag + 2]).unwrap().unwrap();
    let palette = terrain::subchunk(&raw, 4, &registry).unwrap();
    assert_eq!(palette.get(5, 6, 11), Block::STONE.default_state.id);
    assert_eq!(palette.get(11, 6, 5), BlockStateId::AIR);
    key[tag] = BIOMES;
    let height_map = db.try_get(&key[..=tag]).unwrap().unwrap();
    let offset = (11 * 16 + 5) * 2;
    assert_eq!(height_map[offset..offset + 2], 135u16.to_le_bytes());
    assert_eq!(snapshot(&template), template_before);
    assert_eq!(snapshot(&shared), shared_before);

    update(Block::CHEST.default_state.id);
    let rejected = folder.path().join("rejected");
    let before = snapshot(&shared);
    let reason = export_world_edits(&template, &shared, &rejected).unwrap_err();
    assert!(reason.to_string().contains("unsupported terrain edit"));
    assert!(!rejected.exists());
    assert_eq!(snapshot(&template), template_before);
    assert_eq!(snapshot(&shared), before);
}

type LocalBlock = (usize, i32, usize);
const WATERLOGGING_CELLS: [LocalBlock; 4] = [(3, -60, 11), (7, -60, 13), (10, -59, 1), (8, -44, 5)];

fn single_block_layer(entry: &[u8], cells: &[LocalBlock]) -> Vec<u8> {
    let mut words = [0u32; 128];
    for &(x, y, z) in cells {
        let index = (x * 16 + z) * 16 + y.rem_euclid(16) as usize;
        words[index / 32] |= 1 << (index % 32);
    }
    let mut layer = vec![2]; // One bit per block in a disk palette.
    for word in words {
        layer.extend_from_slice(&word.to_le_bytes());
    }
    layer.extend_from_slice(&2u32.to_le_bytes());
    block_entry(&mut layer, "minecraft:air", &[0]);
    layer.extend_from_slice(entry);
    layer
}

fn pending_fluid_record(ticks: &[(&str, Option<i32>, BlockPos, i64)]) -> Result<Vec<u8>, Error> {
    let current_tick = 2414;
    let entries = ticks
        .iter()
        .map(|&(name, depth, BlockPos(pos), remaining)| {
            let mut states = NbtCompound::new();
            if let Some(depth) = depth {
                states.put_int("liquid_depth", depth);
            }
            let mut block = NbtCompound::new();
            block.put_string("name", name.to_owned());
            block.put_compound("states", states);
            block.put_int("version", 18_168_865);

            let mut tick = NbtCompound::new();
            tick.put_compound("blockState", block);
            tick.put_long("time", i64::from(current_tick) + remaining);
            tick.put_int("x", pos.x);
            tick.put_int("y", pos.y);
            tick.put_int("z", pos.z);
            NbtTag::Compound(tick)
        })
        .collect();
    let mut record = NbtCompound::new();
    record.put_int("currentTick", current_tick);
    record.put_list("tickList", entries);
    let mut raw = Vec::new();
    Nbt::from(record).write_to_writer_bedrock_disk(&mut raw)?;
    Ok(raw)
}

fn assert_pending_fluid_ticks(
    chunk: &ChunkData,
    water: BlockPos,
    lava: BlockPos,
    late_lava: BlockPos,
) {
    use crate::tick::TickPriority;
    use sculith_data::fluid::Fluid;

    assert!(!chunk.block_ticks.has_ticks());
    for step in 1..=256 {
        let expected = match step {
            1 => Some((water, &Fluid::WATER)),
            3 => Some((lava, &Fluid::LAVA)),
            256 => Some((late_lava, &Fluid::LAVA)),
            _ => None,
        };
        let due = chunk.fluid_ticks.step_tick();
        assert_eq!(due.len(), usize::from(expected.is_some()));
        if let Some((tick, (position, fluid))) = due.first().zip(expected) {
            assert_eq!(tick.position, position);
            assert!(tick.value.matches_type(fluid));
            assert_eq!(tick.priority, TickPriority::Normal);
        }
    }
    assert!(!chunk.fluid_ticks.has_ticks());
}

#[test]
fn imports_native_pending_fluid_ticks_and_preserves_export_guard()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let template = directory.path().join("bedrock");
    let shared = directory.path().join("sculith");
    let output = directory.path().join("exported");
    let pos = Vector2::new(-1, 0);
    let water = BlockPos::new(-3, -59, 3);
    let lava = BlockPos::new(-12, -44, 5);
    let late_lava = BlockPos::new(-11, -44, 5);
    write_world(&template, false, FLAT_LAYERS);

    let db = DB::open(template.join("db"), bedrock_db_options())?;
    let mut key = [0; 14];
    let tag = SavedDimension::Overworld.write_column_prefix(pos, &mut key);
    key[tag] = SUBCHUNK;
    key[tag + 1] = (-3i8).cast_unsigned();
    let mut lava_block = Vec::new();
    let mut states = Vec::new();
    named_tag(&mut states, sculith_nbt::INT_ID, "liquid_depth", &[0; 4]);
    states.push(0);
    block_entry(&mut lava_block, "minecraft:lava", &states);
    let mut section = vec![9, 1, key[tag + 1]];
    section.extend(single_block_layer(&lava_block, &[(4, -44, 5), (5, -44, 5)]));
    db.put(&key[..tag + 2], &section)?;

    key[tag] = PENDING_TICKS;
    let pending_key = &key[..=tag];
    let pending = pending_fluid_record(&[
        ("minecraft:water", Some(0), water, 7),
        ("minecraft:lava", Some(0), water, 1),
        ("minecraft:water", Some(0), BlockPos::new(-6, -59, 3), 1),
        (
            "minecraft:diamond_block",
            None,
            BlockPos::new(-3, -60, 3),
            1,
        ),
        ("minecraft:lava", Some(0), lava, 3),
        ("minecraft:flowing_water", Some(9), water, 1),
        ("minecraft:lava", Some(0), late_lava, 256),
        ("minecraft:lava", Some(0), late_lava, 257),
        ("minecraft:lava", Some(0), BlockPos::new(4, -44, 5), 1),
        (
            "minecraft:lava",
            Some(0),
            BlockPos::new(-12, i32::MIN, 5),
            1,
        ),
    ])?;
    db.put(pending_key, &pending)?;
    db.close()?;
    let template_before = snapshot(&template);

    let inspection = inspect_terrain(&template, GeneratorPolicy::RequireSource)?;
    assert_eq!(inspection.blockers, 0);
    let stats = import_terrain(&template, &shared)?;
    for stats in [&inspection.stats, &stats] {
        assert_eq!(stats.pending_fluid_ticks_imported, 3);
        assert_eq!(stats.pending_tick_entries_skipped, 7);
    }
    let region_pos = region_of(pos);
    let index = region_chunk_index(pos);
    let path = shared
        .join("region")
        .join(AnvilRegion::file_name(region_pos));
    let mut region = AnvilRegion::open(&path, region_pos)?;
    let raw = region.read_chunk(index)?.ok_or("missing imported chunk")?;
    let chunk = ChunkData::internal_from_bytes(&AnvilRegion::decode_chunk(raw)?, pos)?;
    assert_pending_fluid_ticks(&chunk, water, lava, late_lava);

    let shared_before = snapshot(&shared);
    assert_eq!(
        export_world_edits(&template, &shared, &output)?.block_columns_updated,
        0
    );
    let db = DB::open(output.join("db"), bedrock_db_options())?;
    assert_eq!(
        db.try_get(pending_key)?.as_deref(),
        Some(pending.as_slice())
    );
    db.close()?;
    assert_eq!(snapshot(&shared), shared_before);

    chunk
        .section
        .set_block_absolute_y(10, -60, 8, Block::STONE.default_state.id);
    let edited =
        AnvilRegion::encode_chunk(chunk.internal_to_bytes(), &AnvilChunkConfig::default())?;
    region.stage_chunk(index, edited);
    region.flush(true)?;
    let rejected = directory.path().join("rejected");
    let result = export_world_edits(&template, &shared, &rejected);
    assert!(
        matches!(&result, Err(error) if error.to_string().contains("pending block or fluid ticks")),
        "{result:?}"
    );
    assert!(!rejected.exists());
    assert_eq!(snapshot(&template), template_before);
    Ok(())
}

#[test]
fn rejects_edited_bedrock_column_with_deferred_fluid_work() -> Result<(), Box<dyn std::error::Error>>
{
    use sculith_data::{BlockDirection, fluid::Fluid};

    let directory = tempfile::tempdir()?;
    let template = directory.path().join("bedrock");
    let shared = directory.path().join("sculith");
    let control = directory.path().join("control");
    let rejected = directory.path().join("rejected");
    let pos = Vector2::new(-1, 0);
    let source = BlockPos::new(-1, -59, 8);
    write_world(&template, false, FLAT_LAYERS);
    let template_before = snapshot(&template);
    import_terrain(&template, &shared)?;

    let region_pos = region_of(pos);
    let index = region_chunk_index(pos);
    let path = shared
        .join("region")
        .join(AnvilRegion::file_name(region_pos));
    let mut region = AnvilRegion::open(&path, region_pos)?;
    let bytes = region.read_chunk(index)?.ok_or("missing imported chunk")?;
    let chunk = ChunkData::internal_from_bytes(&AnvilRegion::decode_chunk(bytes)?, pos)?;
    chunk
        .section
        .set_block_absolute_y(10, -60, 8, Block::STONE.default_state.id);
    let save_chunk = |region: &mut AnvilRegion| -> Result<(), Box<dyn std::error::Error>> {
        let encoded =
            AnvilRegion::encode_chunk(chunk.internal_to_bytes(), &AnvilChunkConfig::default())?;
        region.stage_chunk(index, encoded);
        region.flush(true)?;
        Ok(())
    };
    save_chunk(&mut region)?;
    assert_eq!(
        export_world_edits(&template, &shared, &control)?.block_columns_updated,
        1
    );

    assert!(chunk.defer_fluid_edge(source, BlockDirection::East, &Fluid::FLOWING_WATER));
    assert!(!chunk.block_ticks.has_ticks() && !chunk.fluid_ticks.has_ticks());
    save_chunk(&mut region)?;
    let shared_before = snapshot(&shared);
    let result = export_world_edits(&template, &shared, &rejected);
    assert!(
        matches!(&result, Err(error) if error.to_string().contains("pending block or fluid ticks")),
        "{result:?}"
    );
    assert!(!rejected.exists());
    assert_eq!(snapshot(&template), template_before);
    assert_eq!(snapshot(&shared), shared_before);
    Ok(())
}

#[test]
fn excludes_an_unreadable_optional_pending_tick_record() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("bedrock");
    let output = directory.path().join("sculith");
    write_world(&source, false, FLAT_LAYERS);

    let db = DB::open(source.join("db"), bedrock_db_options())?;
    let mut key = [0; 9];
    let tag = SavedDimension::Overworld.write_column_prefix(Vector2::new(-1, 0), &mut key);
    key[tag] = PENDING_TICKS;
    db.put(&key, &[sculith_nbt::COMPOUND_ID])?;
    db.close()?;

    let inspection = inspect_terrain(&source, GeneratorPolicy::RequireSource)?;
    assert_eq!(inspection.blockers, 0);
    let imported = import_terrain(&source, &output)?;
    for stats in [&inspection.stats, &imported] {
        assert_eq!(stats.chunks, 1);
        assert_eq!(stats.pending_fluid_ticks_imported, 0);
        assert_eq!(stats.other_records_excluded, 1);
    }
    Ok(())
}

struct WaterloggingFixture {
    primary: [Vec<u8>; 2],
    source_water: Vec<u8>,
    biomes: Vec<u8>,
}

impl WaterloggingFixture {
    fn write(template: &Path, pos: Vector2<i32>) -> Result<Self, Error> {
        write_world(template, false, FLAT_LAYERS);
        let [drain, retain, fill, create] = WATERLOGGING_CELLS;
        let slab_layer = |half, cells: &[LocalBlock]| {
            let mut states = Vec::new();
            string_tag(&mut states, "minecraft:vertical_half", half);
            states.push(0);
            let mut entry = Vec::new();
            block_entry(&mut entry, "minecraft:oak_slab", &states);
            assert_eq!(entry.pop(), Some(0));
            named_tag(
                &mut entry,
                sculith_nbt::INT_ID,
                "version",
                &17959425i32.to_le_bytes(),
            );
            entry.push(0);
            single_block_layer(&entry, cells)
        };
        let primary = [
            slab_layer("bottom", &[drain, retain, fill]),
            slab_layer("top", &[create]),
        ];
        let mut states = Vec::new();
        named_tag(&mut states, sculith_nbt::INT_ID, "liquid_depth", &[0; 4]);
        states.push(0);
        let mut source_water = Vec::new();
        block_entry(&mut source_water, "minecraft:flowing_water", &states);
        let secondary = single_block_layer(&source_water, &[drain, retain]);

        let db = DB::open(template.join("db"), bedrock_db_options())?;
        let mut key = [0; 14];
        let tag = SavedDimension::Overworld.write_column_prefix(pos, &mut key);
        key[tag] = BIOMES;
        let biomes = db
            .try_get(&key[..=tag])?
            .ok_or_else(|| invalid("missing fixture biomes"))?;
        key[tag] = SUBCHUNK;
        for (i, y) in [-4i8, -3].into_iter().enumerate() {
            key[tag + 1] = y.cast_unsigned();
            let mut raw = vec![9, if i == 0 { 2 } else { 1 }, y.cast_unsigned()];
            raw.extend_from_slice(&primary[i]);
            if i == 0 {
                raw.extend_from_slice(&secondary);
            }
            db.put(&key[..tag + 2], &raw)?;
        }
        db.close()?;
        Ok(Self {
            primary,
            source_water,
            biomes,
        })
    }

    fn assert_export(&self, output: &Path, pos: Vector2<i32>) -> Result<(), Error> {
        let db = DB::open(output.join("db"), bedrock_db_options())?;
        let mut key = [0; 14];
        let tag = SavedDimension::Overworld.write_column_prefix(pos, &mut key);
        key[tag] = BIOMES;
        assert_eq!(
            db.try_get(&key[..=tag])?.as_deref(),
            Some(self.biomes.as_slice())
        );
        key[tag] = SUBCHUNK;
        for (i, y) in [-4i8, -3].into_iter().enumerate() {
            key[tag + 1] = y.cast_unsigned();
            let raw = db
                .try_get(&key[..tag + 2])?
                .ok_or_else(|| invalid("missing exported subchunk"))?;
            assert_eq!(&raw[..3], &[9, 2, y.cast_unsigned()]);
            let end_of_primary = 3 + self.primary[i].len();
            assert_eq!(&raw[3..end_of_primary], self.primary[i].as_slice());
            if i == 0 {
                assert!(
                    raw[end_of_primary..]
                        .windows(self.source_water.len())
                        .any(|entry| entry == self.source_water.as_slice())
                );
            }
        }
        db.close()?;
        Ok(())
    }
}

#[test]
fn exports_waterlogging_changes_in_secondary_layers() -> Result<(), Box<dyn std::error::Error>> {
    use sculith_data::{Property, block_properties::SlabType};

    let directory = tempfile::tempdir()?;
    let template = directory.path().join("bedrock");
    let shared = directory.path().join("sculith");
    let output = directory.path().join("exported");
    let reimported = directory.path().join("reimported");
    let pos = Vector2::new(-1, 0);
    let fixture = WaterloggingFixture::write(&template, pos)?;
    let template_before = snapshot(&template);
    import_terrain(&template, &shared)?;

    let slab = |half, waterlogged| {
        Block::OAK_SLAB
            .state_from_properties(&[Property::SlabType(half), Property::Waterlogged(waterlogged)])
            .map(|state| state.id)
            .ok_or("missing fixture slab state")
    };
    let dry = slab(SlabType::Bottom, false)?;
    let wet = slab(SlabType::Bottom, true)?;
    let dry_top = slab(SlabType::Top, false)?;
    let wet_top = slab(SlabType::Top, true)?;
    let changes = [(wet, dry), (wet, wet), (dry, wet), (dry_top, wet_top)];
    let region_pos = region_of(pos);
    let index = region_chunk_index(pos);
    let open_chunk = |world: &Path| -> Result<_, Box<dyn std::error::Error>> {
        let path = world
            .join("region")
            .join(AnvilRegion::file_name(region_pos));
        let region = AnvilRegion::open(&path, region_pos)?;
        let raw = region.read_chunk(index)?.ok_or("missing imported chunk")?;
        let chunk = ChunkData::internal_from_bytes(&AnvilRegion::decode_chunk(raw)?, pos)?;
        Ok((region, chunk))
    };
    let (mut region, chunk) = open_chunk(&shared)?;
    for ((x, y, z), (before, after)) in WATERLOGGING_CELLS.into_iter().zip(changes) {
        assert_eq!(chunk.section.set_block_absolute_y(x, y, z, after), before);
    }
    let mut save_edits = || -> Result<(), Box<dyn std::error::Error>> {
        let raw =
            AnvilRegion::encode_chunk(chunk.internal_to_bytes(), &AnvilChunkConfig::default())?;
        region.stage_chunk(index, raw);
        region.flush(true)?;
        Ok(())
    };
    save_edits()?;
    let shared_before = snapshot(&shared);
    assert_eq!(
        export_world_edits(&template, &shared, &output)?.block_columns_updated,
        1
    );
    assert_eq!(snapshot(&template), template_before);
    assert_eq!(snapshot(&shared), shared_before);

    fixture.assert_export(&output, pos)?;
    import_terrain(&output, &reimported)?;
    let (_, roundtrip) = open_chunk(&reimported)?;
    for ((x, y, z), (_, expected)) in WATERLOGGING_CELLS.into_iter().zip(changes) {
        assert_eq!(
            roundtrip.section.get_block_absolute_y(x, y, z),
            Some(expected)
        );
    }

    let (x, y, z) = WATERLOGGING_CELLS[0];
    chunk.section.set_block_absolute_y(x, y, z, wet_top);
    save_edits()?;
    let rejected = directory.path().join("rejected");
    let shared_before_rejection = snapshot(&shared);
    let result = export_world_edits(&template, &shared, &rejected);
    assert!(
        matches!(&result, Err(error) if error.to_string().contains("unsupported terrain edit")),
        "{result:?}"
    );
    assert!(!rejected.exists());
    assert_eq!(snapshot(&template), template_before);
    assert_eq!(snapshot(&shared), shared_before_rejection);
    Ok(())
}

#[test]
fn distinguishes_saved_dimensions_at_the_same_coordinates() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("bedrock");
    let destination = directory.path().join("java");
    write_world(&source, false, FLAT_LAYERS);
    let scratch_dimensions = [
        (
            1i32,
            &Biome::NETHER_WASTES,
            &Block::GOLD_BLOCK,
            "minecraft:gold_block",
            8,
        ),
        (
            2,
            &Biome::THE_END,
            &Block::EMERALD_BLOCK,
            "minecraft:emerald_block",
            16,
        ),
    ];
    let db = DB::open(source.join("db"), Options::default()).unwrap();
    for (dimension, biome, _, name, sections) in scratch_dimensions {
        let mut key = (-1i32).to_le_bytes().to_vec();
        key.extend_from_slice(&0i32.to_le_bytes());
        key.extend_from_slice(&dimension.to_le_bytes());
        key.push(VERSION);
        db.put(&key, &[CHUNK_VERSION]).unwrap();
        key[12] = BIOMES;
        let mut biomes = vec![0; 512];
        biomes.push(1);
        biomes.extend_from_slice(&u32::from(biome.be_network_id).to_le_bytes());
        biomes.extend(std::iter::repeat_n(0xff, sections - 1));
        db.put(&key, &biomes).unwrap();
        key[12] = SUBCHUNK;
        key.push(0);
        let mut terrain = vec![9, 1, 0, 0];
        block_entry(&mut terrain, name, &[0]);
        db.put(&key, &terrain).unwrap();
        if dimension == 2 {
            key[13] = 1;
            let mut states = Vec::new();
            named_tag(&mut states, sculith_nbt::BYTE_ID, "infiniburn_bit", &[1]);
            states.push(END_ID);
            let mut platform = vec![9, 1, 1, 0];
            block_entry(&mut platform, "minecraft:bedrock", &states);
            db.put(&key, &platform).unwrap();
        }
    }
    db.close().unwrap();
    let before = snapshot(&source);
    let inspection = inspect_terrain(&source, GeneratorPolicy::RequireSource).unwrap();
    assert_eq!(inspection.blockers, 0, "{:?}", inspection.blocker_examples);
    assert_eq!((inspection.stats.chunks, inspection.stats.regions), (3, 3));
    let stats = import_terrain(&source, &destination).unwrap();
    assert_eq!((stats.chunks, stats.regions), (3, 3));
    assert_eq!(snapshot(&source), before);

    let pos = Vector2::new(-1, 0);
    let region_pos = region_of(pos);
    for (id, biome, expected, _, _) in scratch_dimensions {
        let dimension = SavedDimension::from_disk(id).unwrap().target();
        let folders = LevelFolder::for_dimension(destination.clone(), &dimension);
        let path = folders
            .region_folder
            .join(AnvilRegion::file_name(region_pos));
        assert!(path.is_file());
        let region = AnvilRegion::open_read_only(&path, region_pos).unwrap();
        let raw = region.read_chunk(region_chunk_index(pos)).unwrap().unwrap();
        let bytes = AnvilRegion::decode_chunk(raw).unwrap();
        let chunk = ChunkData::internal_from_bytes(&bytes, pos).unwrap();
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(expected.default_state.id)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 128, 0),
            Some(BlockStateId::AIR)
        );
        assert_eq!(
            chunk.section.get_rough_biome_absolute_y(0, 128, 0),
            Some(biome.id)
        );
        if id == 2 {
            assert_eq!(
                chunk.section.get_block_absolute_y(0, 16, 0),
                Some(Block::BEDROCK.default_state.id)
            );
        }
    }
}

#[test]
fn malformed_block_entities_leave_no_destination() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("bedrock");
    let destination = directory.path().join("java");
    write_world(&source, false, FLAT_LAYERS);
    let db = DB::open(source.join("db"), Options::default()).unwrap();
    let mut key = (-1i32).to_le_bytes().to_vec();
    key.extend_from_slice(&0i32.to_le_bytes());
    key.push(BLOCK_ENTITY);
    db.put(&key, &[sculith_nbt::COMPOUND_ID, 0]).unwrap();
    db.close().unwrap();
    let before = snapshot(&source);
    let error = import_terrain(&source, &destination).unwrap_err();
    assert!(error.to_string().contains("Bedrock NBT"));
    assert!(!destination.exists());
    assert_eq!(snapshot(&source), before);
}

fn write_livestock_fixture(source: &Path, pos: Vector2<i32>) {
    use sculith_nbt::{compound::NbtCompound, tag::NbtTag};

    write_world(source, false, FLAT_LAYERS);
    let db = DB::open(source.join("db"), Options::default()).unwrap();

    let mut record = NbtCompound::new();
    record.put_string("identifier", "minecraft:pig".into());
    record.put_long("UniqueID", -101);
    record.put_list(
        "Pos",
        vec![(-2.5f32).into(), (-60f32).into(), 3.5f32.into()],
    );
    record.put_list("Rotation", vec![90f32.into(), 0f32.into()]);
    record.put_int("Age", -450);
    record.put_bool("IsBaby", true);
    record.put_bool("Persistent", true);
    record.put_string("CustomName", "{새끼 돼지".into());
    let mut health = NbtCompound::new();
    health.put_string("Name", "minecraft:health".into());
    health.put_float("Base", 10.0);
    health.put_float("Current", 3.0);
    record.put_list("Attributes", vec![NbtTag::Compound(health)]);

    let put = |id: [u8; 8], bytes: Vec<u8>| {
        let mut key = actors::ACTOR_PREFIX.to_vec();
        key.extend_from_slice(&id);
        db.put(&key, &bytes).unwrap();
    };
    let encode = |record: NbtCompound| {
        let mut bytes = Vec::new();
        Nbt::from(record)
            .write_to_writer_bedrock_disk(&mut bytes)
            .unwrap();
        bytes
    };
    let key = [0, 0, 0, 1, 0, 0, 0, 243];
    let mut bytes = encode(record.clone());
    assert_eq!(bytes.pop(), Some(sculith_nbt::END_ID));
    let mut component = Vec::new();
    named_tag(
        &mut component,
        sculith_nbt::STRING_ID,
        "StorageKey",
        &[8, 0, 0, 0, 0, 1, 0, 0, 0, 243],
    );
    component.push(sculith_nbt::END_ID);
    let mut internal = Vec::new();
    named_tag(
        &mut internal,
        sculith_nbt::COMPOUND_ID,
        "EntityStorageKeyComponent",
        &component,
    );
    internal.push(sculith_nbt::END_ID);
    named_tag(
        &mut bytes,
        sculith_nbt::COMPOUND_ID,
        "internalComponents",
        &internal,
    );
    bytes.push(sculith_nbt::END_ID);
    put(key, bytes);
    let linked = [0, 0, 0, 1, 0, 0, 0, 244];
    let mut attached = record.clone();
    attached.put_long("UniqueID", -102);
    attached.put_long("LeasherID", 42);
    put(linked, encode(attached));
    let rider = [0, 0, 0, 1, 0, 0, 0, 246];
    let mut riding = record.clone();
    riding.put_long("UniqueID", -103);
    put(rider, encode(riding));
    let vehicle = [0, 0, 0, 1, 0, 0, 0, 247];
    let mut boat = NbtCompound::new();
    boat.put_string("identifier", "minecraft:boat".into());
    let mut link = NbtCompound::new();
    link.put_long("entityID", -103);
    boat.put_list("LinksTag", vec![NbtTag::Compound(link)]);
    put(vehicle, encode(boat));
    let elsewhere = [0, 0, 0, 1, 0, 0, 0, 245];
    record.put_long("UniqueID", -104);
    record.put_list("Pos", vec![2.5f32.into(), (-60f32).into(), 3.5f32.into()]);
    put(elsewhere, encode(record));

    let mut index = b"digp".to_vec();
    index.extend_from_slice(&pos.x.to_le_bytes());
    index.extend_from_slice(&pos.y.to_le_bytes());
    db.put(
        &index,
        &[key, key, linked, elsewhere, rider, vehicle].concat(),
    )
    .unwrap();
    db.close().unwrap();
}

#[test]
fn imported_livestock_is_indexed_once_and_writes_the_existing_entity_format() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("bedrock");
    let pos = Vector2::new(-1, 0);
    write_livestock_fixture(&source, pos);
    let before = snapshot(&source);
    let inspection = inspect_terrain(&source, GeneratorPolicy::RequireSource).unwrap();
    assert_eq!(inspection.blockers, 0);
    assert_eq!(inspection.stats.entities_imported, 1);
    assert_eq!(inspection.stats.entity_records_excluded, 4);
    assert_eq!(inspection.stats.skipped_actor_examples.len(), 4);
    let read = |name: &str| {
        let destination = directory.path().join(name);
        let stats = import_terrain(&source, &destination).unwrap();
        assert_eq!(
            (stats.entities_imported, stats.entity_records_excluded),
            (1, 4)
        );
        let region_pos = region_of(pos);
        let region = AnvilRegion::open(
            &destination
                .join("entities")
                .join(AnvilRegion::file_name(region_pos)),
            region_pos,
        )
        .unwrap();
        let bytes =
            AnvilRegion::decode_chunk(region.read_chunk(region_chunk_index(pos)).unwrap().unwrap())
                .unwrap();
        <ChunkEntityData as crate::chunk::format::anvil::SingleChunkDataSerializer>::from_bytes(
            &bytes, pos,
        )
        .unwrap()
        .data
        .into_inner()
        .unwrap()
    };
    let first = read("java");
    assert_eq!(first, read("java-again"));
    assert_eq!(first.len(), 1);
    let imported = &first[0];
    assert_eq!(imported.get_string("id"), Some("minecraft:pig"));
    assert_eq!(imported.get_int("Age"), Some(-450));
    assert_eq!(imported.get_float("Health"), Some(3.0));
    assert_eq!(imported.get_bool("PersistenceRequired"), Some(true));
    assert_eq!(
        imported
            .get_compound("CustomName")
            .unwrap()
            .get_string("text"),
        Some("{새끼 돼지")
    );
    assert!(imported.get_uuid("UUID").is_some());
    assert_eq!(snapshot(&source), before);
}

#[test]
fn unmapped_terrain_leaves_no_destination() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("bedrock");
    let destination = directory.path().join("java");
    write_world(&source, true, FLAT_LAYERS);
    let db = DB::open(source.join("db"), Options::default()).unwrap();
    let mut key = [0; 9];
    key[8] = VERSION;
    db.put(&key, &[CHUNK_VERSION - 1]).unwrap();
    db.close().unwrap();
    let before = snapshot(&source);
    let inspection = inspect_terrain(&source, GeneratorPolicy::RequireSource).unwrap();
    assert_eq!(inspection.blockers, 2);
    assert_eq!(inspection.stats.chunks, 0);
    assert!(
        inspection.blocker_examples[0]
            .to_string()
            .contains("example:unmapped")
    );
    assert!(
        inspection.blocker_examples[1]
            .to_string()
            .contains("unsupported Bedrock chunk version")
    );
    let error = import_terrain(&source, &destination).unwrap_err();
    assert!(error.to_string().contains("example:unmapped"));
    assert!(!destination.exists());
    assert_eq!(snapshot(&source), before);
}

#[test]
fn missing_generator_requires_an_explicit_policy_for_new_chunks() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("bedrock");
    let destination = directory.path().join("java");
    write_world(&source, false, "");
    let before = snapshot(&source);

    let inspection = inspect_terrain(&source, GeneratorPolicy::RequireSource).unwrap();
    assert_eq!((inspection.blockers, inspection.stats.chunks), (1, 1));
    assert!(
        inspection.blocker_examples[0]
            .to_string()
            .contains("--new-chunks=normal")
    );
    assert!(import_terrain(&source, &destination).is_err());
    assert!(!destination.exists());
    assert_eq!(snapshot(&source), before);

    let policy = GeneratorPolicy::NormalIfUnspecified;
    let inspection = inspect_terrain(&source, policy).unwrap();
    assert_eq!((inspection.blockers, inspection.stats.chunks), (0, 1));
    assert!(inspection.stats.default_generator_selected);
    let stats = import_terrain_with_generator(&source, &destination, policy).unwrap();
    assert!(stats.default_generator_selected);
    let info = AnvilLevelInfo.read_world_info(&destination).unwrap();
    assert_eq!(info.world_gen_settings.seed, -764);
    assert_eq!(
        info.world_gen_settings.dimensions[OVERWORLD.minecraft_name]
            .generator
            .generator_type,
        "minecraft:noise"
    );
    assert_eq!(snapshot(&source), before);
}

fn write_player_fixture(
    source: &Path,
    key: &str,
    body_key: &str,
    dimensions: [i32; 2],
    game_mode: i32,
) {
    let mut alias = vec![COMPOUND_ID, 0, 0];
    string_tag(&mut alias, "ServerId", body_key);
    alias.push(END_ID);

    let mut body = vec![COMPOUND_ID, 0, 0];
    string_tag(&mut body, "identifier", "minecraft:player");
    for (name, value) in [
        ("DimensionId", dimensions[0]),
        ("PlayerGameMode", game_mode),
        ("PlayerLevel", 4),
        ("SelectedInventorySlot", 0),
        ("SpawnX", -3),
        ("SpawnY", if dimensions[1] == 0 { -59 } else { 65 }),
        ("SpawnZ", 3),
        ("SpawnDimension", dimensions[1]),
        ("SpawnBlockPositionX", i32::MIN),
    ] {
        named_tag(&mut body, sculith_nbt::INT_ID, name, &value.to_le_bytes());
    }
    named_tag(
        &mut body,
        sculith_nbt::FLOAT_ID,
        "PlayerLevelProgress",
        &(7.0f32 / 15.0).to_le_bytes(),
    );
    let position = [-3.5, if dimensions[0] == 0 { -57.38 } else { 66.62 }, 3.5];
    for (name, values) in [
        ("Pos", position.as_slice()),
        ("Rotation", [47.0, -18.0].as_slice()),
    ] {
        let mut list = vec![sculith_nbt::FLOAT_ID];
        list.extend_from_slice(&u32::try_from(values.len()).unwrap().to_le_bytes());
        for &value in values {
            list.extend_from_slice(&f32::to_le_bytes(value));
        }
        named_tag(&mut body, sculith_nbt::LIST_ID, name, &list);
    }
    let mut inventory = vec![COMPOUND_ID, 1, 0, 0, 0];
    string_tag(&mut inventory, "Name", "minecraft:potion");
    named_tag(
        &mut inventory,
        sculith_nbt::SHORT_ID,
        "Damage",
        &14i16.to_le_bytes(),
    );
    named_tag(&mut inventory, sculith_nbt::BYTE_ID, "Slot", &[12]);
    named_tag(&mut inventory, sculith_nbt::BYTE_ID, "Count", &[1]);
    inventory.push(END_ID);
    named_tag(&mut body, sculith_nbt::LIST_ID, "Inventory", &inventory);
    body.push(END_ID);

    let db = DB::open(source.join("db"), Options::default()).unwrap();
    db.put(key.as_bytes(), &alias).unwrap();
    db.put(body_key.as_bytes(), &body).unwrap();
    db.close().unwrap();
}

#[test]
fn imports_a_selected_player_and_rejects_duplicate_player_links() {
    use crate::data::player_data::{PlayerDataStorage, SAVED_WORLD_ROOT};
    use uuid::Uuid;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("bedrock");
    write_world(&source, false, FLAT_LAYERS);
    let key = "player_0123456";
    let body_key = "player_server_eee37dc7-41a2-4e3f-9265-8877db158165";
    let player = Uuid::from_u128(1);
    write_player_fixture(&source, key, body_key, [0, 0], 0);
    let untouched = snapshot(&source);

    let map = temp.path().join("map.json");
    let selected = serde_json::json!({"source": key, "uuid": player});
    fs::write(&map, serde_json::to_vec(&[&selected]).unwrap()).unwrap();
    let options = ImportOptions {
        generator: GeneratorPolicy::RequireSource,
        player_map: Some(&map),
    };
    let report = inspect_world(&source, options).unwrap();
    assert_eq!(report.blockers, 0);
    assert_eq!(report.stats.players_imported, 1);
    let output = temp.path().join("sculith");
    assert_eq!(
        import_world(&source, &output, options)
            .unwrap()
            .players_imported,
        1
    );
    let data = PlayerDataStorage::new(output.join("players/data"), true);
    let (found, record) = data.load_player_data(&player).unwrap();
    assert!(found);
    assert_eq!(record.get_int("XpTotal"), Some(47));
    let position = record.get_list("Pos").unwrap();
    assert!((position[1].extract_double().unwrap() + 59.0).abs() < 0.00001);
    let inventory = record.get_list("Inventory").unwrap();
    let potion = inventory[0].extract_compound().unwrap();
    assert_eq!(potion.get_byte("Slot"), Some(12));
    assert_eq!(potion.get_string("id"), Some("minecraft:potion"));
    let respawn = record.get_compound("respawn").unwrap();
    assert_eq!(respawn.get_string(SAVED_WORLD_ROOT), Some(""));
    assert_eq!(respawn.get_float("yaw"), Some(0.0));
    assert_eq!(respawn.get_float("pitch"), Some(0.0));
    assert_eq!(
        respawn.get("pos"),
        Some(&NbtTag::IntArray(vec![-3, -59, 3]))
    );

    let repeated = serde_json::json!({"source": body_key, "uuid": Uuid::from_u128(2)});
    fs::write(&map, serde_json::to_vec(&[selected, repeated]).unwrap()).unwrap();
    let report = inspect_world(&source, options).unwrap();
    assert_eq!(report.blockers, 1);
    assert!(
        report.blocker_examples[0]
            .to_string()
            .contains("repeated Bedrock player record")
    );
    let output = temp.path().join("duplicate");
    assert!(import_world(&source, &output, options).is_err());
    assert!(!output.exists());
    assert_eq!(snapshot(&source), untouched);
}

#[test]
fn imports_players_with_separate_saved_and_respawn_dimensions() {
    use crate::data::player_data::{PlayerDataStorage, SAVED_WORLD_ROOT};
    use uuid::Uuid;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("bedrock");
    write_world(&source, false, FLAT_LAYERS);
    let key = "player_0123456";
    let body_key = "player_server_eee37dc7-41a2-4e3f-9265-8877db158165";
    write_player_fixture(&source, key, body_key, [2, 1], 0);
    let player = Uuid::from_u128(1);
    let map = temp.path().join("map.json");
    let selected = serde_json::json!([{"source": key, "uuid": player}]);
    fs::write(&map, serde_json::to_vec(&selected).unwrap()).unwrap();
    let output = temp.path().join("sculith");
    let options = ImportOptions {
        generator: GeneratorPolicy::RequireSource,
        player_map: Some(&map),
    };
    assert_eq!(
        import_world(&source, &output, options)
            .unwrap()
            .players_imported,
        1
    );
    let data = PlayerDataStorage::new(output.join("players/data"), true);
    let (found, record) = data.load_player_data(&player).unwrap();
    assert!(found);
    assert_eq!(record.get_string("Dimension"), Some("minecraft:the_end"));
    let respawn = record.get_compound("respawn").unwrap();
    assert_eq!(respawn.get_string(SAVED_WORLD_ROOT), Some(""));
    assert_eq!(
        respawn.get_string("dimension"),
        Some("minecraft:the_nether")
    );
    assert_eq!(respawn.get("pos"), Some(&NbtTag::IntArray(vec![-3, 65, 3])));
}

fn set_level_tag(
    source: &Path,
    name: &str,
    value: NbtTag,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut level = read_level_nbt(source)?;
    level.root_tag.put(name, value);
    let mut payload = Vec::new();
    level.write_to_writer_bedrock_disk(&mut payload)?;
    let mut bytes = STORAGE_VERSION.to_le_bytes().to_vec();
    bytes.extend_from_slice(&u32::try_from(payload.len())?.to_le_bytes());
    bytes.extend_from_slice(&payload);
    fs::write(source.join("level.dat"), bytes)?;
    Ok(())
}

#[test]
fn preserves_bedrock_world_difficulty_and_rejects_invalid_metadata()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("bedrock");
    write_world(&source, false, FLAT_LAYERS);
    let registry = terrain::TerrainRegistry::load()?;
    let policy = GeneratorPolicy::RequireSource;
    assert_eq!(
        read_level(&source, &registry, policy)?.info.difficulty,
        Difficulty::Normal,
    );
    for (id, difficulty) in [
        (0, Difficulty::Peaceful),
        (1, Difficulty::Easy),
        (2, Difficulty::Normal),
        (3, Difficulty::Hard),
    ] {
        set_level_tag(&source, "Difficulty", NbtTag::Int(id))?;
        assert_eq!(
            read_level(&source, &registry, policy)?.info.difficulty,
            difficulty
        );
    }

    set_level_tag(&source, "Difficulty", NbtTag::Int(1))?;
    set_level_tag(
        &source,
        "LevelName",
        NbtTag::String("Bedrock template".into()),
    )?;
    let db = DB::open(source.join("db"), bedrock_db_options())?;
    write_storage_column(&db, BlockPos::new(16, 0, 0), 0, 2);
    db.close()?;
    let untouched = snapshot(&source);
    let imported = directory.path().join("imported");
    import_terrain(&source, &imported)?;
    let mut world = AnvilLevelInfo.read_world_info(&imported)?;
    assert_eq!(world.difficulty, Difficulty::Easy);
    world.difficulty = Difficulty::Hard;
    "Sculith world".clone_into(&mut world.level_name);
    AnvilLevelInfo.write_world_info(&world, &imported)?;
    let imported_before_export = snapshot(&imported);

    let storage_only = directory.path().join("storage-only");
    export_storage(&source, &imported, &storage_only)?;
    assert_eq!(
        fs::read(storage_only.join("level.dat"))?,
        fs::read(source.join("level.dat"))?
    );

    let exported = directory.path().join("exported");
    export_world(
        &source,
        &imported,
        &exported,
        StorageExportOptions {
            include_world_state: true,
            ..StorageExportOptions::default()
        },
    )?;
    let exported_level = read_level_nbt(&exported)?.root_tag;
    assert_eq!(exported_level.get("Difficulty"), Some(&NbtTag::Int(3)));
    assert_eq!(
        exported_level.get_string("LevelName"),
        Some("Bedrock template")
    );
    let reimported = directory.path().join("reimported");
    import_terrain(&exported, &reimported)?;
    assert_eq!(
        AnvilLevelInfo.read_world_info(&reimported)?.difficulty,
        Difficulty::Hard
    );
    assert_eq!(snapshot(&source), untouched);
    assert_eq!(snapshot(&imported), imported_before_export);

    let rejected = directory.path().join("rejected");
    for value in [NbtTag::Int(-1), NbtTag::Int(4), NbtTag::Byte(1)] {
        set_level_tag(&source, "Difficulty", value)?;
        let untouched = snapshot(&source);
        let result = import_terrain(&source, &rejected);
        assert!(
            matches!(&result, Err(error) if error.to_string().contains("invalid Bedrock world Difficulty")),
            "{result:?}"
        );
        assert!(!rejected.exists());
        assert_eq!(snapshot(&source), untouched);
    }
    Ok(())
}

#[test]
fn exports_changed_overworld_spawn_and_preserves_automatic_height()
-> Result<(), Box<dyn std::error::Error>> {
    use sculith_nbt::nbt_compress::{read_gzip_compound_tag, write_gzip_compound_tag};

    let directory = tempfile::tempdir()?;
    let source = directory.path().join("bedrock");
    let shared = directory.path().join("sculith");
    write_world(&source, false, FLAT_LAYERS);
    set_level_tag(&source, "SpawnY", NbtTag::Int(AUTOMATIC_SPAWN_Y))?;
    set_level_tag(&source, "SpawnAngle", NbtTag::Float(10.0))?;
    set_level_tag(&source, "currentTick", NbtTag::Long(2488))?;
    let db = DB::open(source.join("db"), bedrock_db_options())?;
    write_storage_column(&db, BlockPos::new(16, 0, 0), 0, 2);
    db.close()?;
    let source_before = snapshot(&source);
    import_terrain(&source, &shared)?;

    let mut saved = AnvilLevelInfo.read_world_info(&shared)?;
    assert_eq!((saved.spawn_x, saved.spawn_y, saved.spawn_z), (-3, -58, 3));
    saved.game_rules.advance_weather = false;
    saved.spawn_yaw = 30.0;
    saved.spawn_pitch = 15.0;
    let options = StorageExportOptions {
        include_world_state: true,
        ..StorageExportOptions::default()
    };
    for (name, y, native_y) in [("automatic", -58, AUTOMATIC_SPAWN_Y), ("changed", -51, -51)] {
        saved.spawn_y = y;
        AnvilLevelInfo.write_world_info(&saved, &shared)?;
        let shared_before = snapshot(&shared);
        let exported = directory.path().join(name);
        export_world(&source, &shared, &exported, options)?;
        let native = read_level_nbt(&exported)?.root_tag;
        assert_eq!(native.get("SpawnX"), Some(&NbtTag::Int(-3)));
        assert_eq!(native.get("SpawnY"), Some(&NbtTag::Int(native_y)));
        assert_eq!(native.get("SpawnZ"), Some(&NbtTag::Int(3)));
        assert_eq!(native.get("SpawnAngle"), Some(&NbtTag::Float(10.0)));
        assert_eq!(native.get_long("currentTick"), Some(2488));
        assert_eq!(native.get_byte("doweathercycle"), Some(0));
        let reimported = directory.path().join(format!("{name}-reimported"));
        import_terrain(&exported, &reimported)?;
        let level = AnvilLevelInfo.read_world_info(&reimported)?;
        assert_eq!((level.spawn_x, level.spawn_y, level.spawn_z), (-3, y, 3));
        assert_eq!(snapshot(&shared), shared_before);
    }

    let storage_only = directory.path().join("storage-only");
    export_storage(&source, &shared, &storage_only)?;
    assert_eq!(
        fs::read(storage_only.join("level.dat"))?,
        fs::read(source.join("level.dat"))?
    );

    let rejected = directory.path().join("rejected");
    saved.spawn_y = AUTOMATIC_SPAWN_Y;
    AnvilLevelInfo.write_world_info(&saved, &shared)?;
    let result = export_world(&source, &shared, &rejected, options);
    assert!(
        matches!(&result, Err(error) if error.to_string().contains("Sculith spawn is out of Bedrock world bounds"))
    );
    assert!(!rejected.exists());

    saved.spawn_y = -51;
    AnvilLevelInfo.write_world_info(&saved, &shared)?;
    let metadata = shared.join("level.dat");
    let mut root = read_gzip_compound_tag(File::open(&metadata)?)?;
    let Some(NbtTag::Compound(data)) = root.child_tags.get_mut("Data") else {
        return Err("missing Anvil level data".into());
    };
    let Some(NbtTag::Compound(spawn)) = data.child_tags.get_mut("spawn") else {
        return Err("missing saved spawn".into());
    };
    spawn.put_string("dimension", "minecraft:the_nether".to_owned());
    write_gzip_compound_tag(root, File::create(metadata)?)?;
    let result = export_world(&source, &shared, &rejected, options);
    assert!(
        matches!(&result, Err(error) if error.to_string().contains("Bedrock export requires an Overworld spawn"))
    );
    assert!(!rejected.exists());
    assert_eq!(snapshot(&source), source_before);
    Ok(())
}

#[test]
fn resolves_selected_players_default_game_mode_from_the_source_world()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::data::player_data::PlayerDataStorage;
    use uuid::Uuid;

    let temp = tempfile::tempdir()?;
    let source = temp.path().join("bedrock");
    write_world(&source, false, FLAT_LAYERS);
    set_level_tag(&source, "GameType", NbtTag::Int(1))?;
    let default_key = "player_0123456";
    let explicit_key = "player_0123457";
    write_player_fixture(&source, default_key, "player_server_a1", [0, 0], 5);
    write_player_fixture(&source, explicit_key, "player_server_a2", [0, 0], 0);
    let untouched = snapshot(&source);

    let map = temp.path().join("map.json");
    let default_player = Uuid::from_u128(1);
    let explicit_player = Uuid::from_u128(2);
    let selected = serde_json::json!([
        {"source": default_key, "uuid": default_player},
        {"source": explicit_key, "uuid": explicit_player},
    ]);
    fs::write(&map, serde_json::to_vec(&selected)?)?;
    let options = ImportOptions {
        generator: GeneratorPolicy::RequireSource,
        player_map: Some(&map),
    };

    let inspection = inspect_world(&source, options)?;
    assert_eq!(inspection.blockers, 0, "{:?}", inspection.blocker_examples);
    assert_eq!(inspection.stats.players_imported, 2);
    let output = temp.path().join("sculith");
    assert_eq!(import_world(&source, &output, options)?.players_imported, 2);
    let data = PlayerDataStorage::new(output.join("players/data"), true);
    for (id, expected) in [(default_player, 1), (explicit_player, 0)] {
        let (found, record) = data.load_player_data(&id)?;
        assert!(found);
        assert_eq!(record.get_int("playerGameType"), Some(expected));
    }
    assert_eq!(snapshot(&source), untouched);
    Ok(())
}

#[test]
fn rejects_selected_player_with_missing_or_invalid_world_game_type()
-> Result<(), Box<dyn std::error::Error>> {
    use uuid::Uuid;

    for game_type in [None, Some(NbtTag::Int(5)), Some(NbtTag::String("1".into()))] {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("bedrock");
        write_world(&source, false, FLAT_LAYERS);
        if let Some(game_type) = game_type {
            set_level_tag(&source, "GameType", game_type)?;
        }
        let key = "player_0123456";
        write_player_fixture(&source, key, "player_server_a1", [0, 0], 5);
        let untouched = snapshot(&source);

        let map = temp.path().join("map.json");
        let selected = serde_json::json!([{"source": key, "uuid": Uuid::from_u128(1)}]);
        fs::write(&map, serde_json::to_vec(&selected)?)?;
        let options = ImportOptions {
            generator: GeneratorPolicy::RequireSource,
            player_map: Some(&map),
        };

        let inspection = inspect_world(&source, options)?;
        assert_eq!(inspection.blockers, 1);
        assert_eq!(inspection.stats.players_imported, 0);
        assert!(
            inspection.blocker_examples[0]
                .to_string()
                .contains("level.dat GameType")
        );
        let output = temp.path().join("sculith");
        let result = import_world(&source, &output, options);
        assert!(
            matches!(&result, Err(error) if error.to_string().contains("level.dat GameType")),
            "{result:?}"
        );
        assert!(!output.exists());
        assert_eq!(snapshot(&source), untouched);
    }
    Ok(())
}

#[test]
fn retains_saved_bedrock_game_rules_with_their_native_types() {
    let mut data = NbtCompound::new();
    data.put_bool("dodaylightcycle", false);
    data.put_bool("keepinventory", true);
    data.put_bool("falldamage", false);
    data.put_int("randomtickspeed", 7);
    data.put_int("playerssleepingpercentage", 28);
    data.put_bool("showcoordinates", true);
    let mut rules = GameRuleRegistry::default();
    import_game_rules(&data, &mut rules).unwrap();
    assert!(!rules.advance_time);
    assert!(rules.keep_inventory);
    assert!(!rules.fall_damage);
    assert_eq!(rules.random_tick_speed, 7);
    assert_eq!(rules.players_sleeping_percentage, 28);
    assert!(rules.pvp);

    data.put_string("randomtickspeed", "7".to_owned());
    assert!(import_game_rules(&data, &mut rules).is_err());
}
