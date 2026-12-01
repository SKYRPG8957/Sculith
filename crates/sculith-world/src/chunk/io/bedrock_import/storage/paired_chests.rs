use pumpkin_data::{
    Block, BlockStateId,
    block_properties::{ChestLikeProperties, ChestType},
};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::{position::BlockPos, vector3::Vector3};

use super::{
    SavedContainer, StorageItemRegistry, TerrainRegistry, convert_contents, read_container_block,
};
use crate::chunk::ChunkData;

pub(in crate::chunk::io::bedrock_import) fn has_pair_fields(saved: &NbtCompound) -> bool {
    ["pairx", "pairz", "pairlead"]
        .into_iter()
        .any(|field| saved.get(field).is_some())
}

pub(super) struct Half {
    pub position: BlockPos,
    pub state: BlockStateId,
    pub entity: NbtCompound,
}

fn paired_position(saved: &NbtCompound, y: i32) -> Result<BlockPos, String> {
    let x = saved.get_int("pairx").ok_or("missing paired chest x")?;
    let z = saved.get_int("pairz").ok_or("missing paired chest z")?;
    Ok(BlockPos::new(x, y, z))
}

fn leads_pair(saved: &NbtCompound) -> Result<bool, String> {
    match saved.get("pairlead") {
        Some(NbtTag::Byte(1)) => Ok(true),
        None | Some(NbtTag::Byte(0)) => Ok(false),
        _ => Err("invalid paired chest lead flag".into()),
    }
}

pub(super) fn convert<'a>(
    saved: &NbtCompound,
    position: BlockPos,
    chunk: &ChunkData,
    terrain: &TerrainRegistry,
    items: &StorageItemRegistry,
    lookup: impl FnOnce(BlockPos) -> Option<&'a NbtCompound>,
) -> Result<[Half; 2], String> {
    let pair = paired_position(saved, position.0.y)?;
    if position.chunk_position() != pair.chunk_position() {
        return Err("paired chest crosses a chunk boundary".into());
    }
    let partner = lookup(pair).ok_or("missing paired chest record")?;
    if partner.get_string("id") != Some("Chest")
        || paired_position(partner, position.0.y)? != position
    {
        return Err("paired chest links are not reciprocal".into());
    }
    let lead = leads_pair(saved)?;
    if lead == leads_pair(partner)? {
        return Err("paired chest must have one lead".into());
    }
    let mut first =
        ChestLikeProperties::from_state_id(read_container_block(chunk, &Block::CHEST, position)?);
    let mut second =
        ChestLikeProperties::from_state_id(read_container_block(chunk, &Block::CHEST, pair)?);
    if first.r#type != ChestType::Single
        || second.r#type != ChestType::Single
        || first.facing != second.facing
    {
        return Err("paired chest blocks have incompatible states".into());
    }
    // Both positions are in the same chunk, so horizontal differences fit in i32.
    let offset = Vector3::new(pair.0.x - position.0.x, 0, pair.0.z - position.0.z);
    (first.r#type, second.r#type) = if offset == first.facing.rotate_clockwise().to_offset() {
        (ChestType::Left, ChestType::Right)
    } else if offset == first.facing.rotate_counter_clockwise().to_offset() {
        (ChestType::Right, ChestType::Left)
    } else {
        return Err("paired chest blocks are not side by side".into());
    };

    let container = SavedContainer::from_bedrock_name("Chest").expect("chest container definition");
    let first_entity = convert_contents(saved, &container, position, terrain, items, true)?;
    let second_entity = convert_contents(partner, &container, pair, terrain, items, true)?;
    Ok([
        Half {
            position,
            state: first.to_state_id(&Block::CHEST),
            entity: first_entity,
        },
        Half {
            position: pair,
            state: second.to_state_id(&Block::CHEST),
            entity: second_entity,
        },
    ])
}
