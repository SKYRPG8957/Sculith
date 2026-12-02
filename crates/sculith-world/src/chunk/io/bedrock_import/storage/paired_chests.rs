use sculith_data::{
    Block, BlockStateId,
    block_properties::{ChestLikeProperties, ChestType},
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::{position::BlockPos, vector3::Vector3};

use super::{SavedContainer, StorageItemRegistry, TerrainRegistry, convert_contents};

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

pub(super) fn paired_position(saved: &NbtCompound, position: BlockPos) -> Result<BlockPos, String> {
    let x = saved.get_int("pairx").ok_or("missing paired chest x")?;
    let z = saved.get_int("pairz").ok_or("missing paired chest z")?;
    if !matches!(
        (x.abs_diff(position.0.x), z.abs_diff(position.0.z)),
        (1, 0) | (0, 1)
    ) {
        return Err("paired chest blocks are not side by side".into());
    }
    Ok(BlockPos::new(x, position.0.y, z))
}

fn leads_pair(saved: &NbtCompound) -> Result<Option<bool>, String> {
    match saved.get("pairlead") {
        Some(NbtTag::Byte(1)) => Ok(Some(true)),
        Some(NbtTag::Byte(0)) => Ok(Some(false)),
        None => Ok(None),
        _ => Err("invalid paired chest lead flag".into()),
    }
}

#[derive(Clone, Copy)]
pub(super) struct SavedHalf<'a> {
    pub record: &'a NbtCompound,
    pub position: BlockPos,
    pub state: BlockStateId,
}

pub(super) fn convert(
    first: SavedHalf<'_>,
    second: SavedHalf<'_>,
    terrain: &TerrainRegistry,
    items: &StorageItemRegistry,
) -> Result<[Half; 2], String> {
    let SavedHalf {
        record: saved,
        position,
        state: first_state,
    } = first;
    let SavedHalf {
        record: partner,
        position: pair,
        state: second_state,
    } = second;
    if partner.get_string("id") != Some("Chest") || paired_position(partner, pair)? != position {
        return Err("paired chest links are not reciprocal".into());
    }
    let first_lead = leads_pair(saved)?;
    let second_lead = leads_pair(partner)?;
    // Dragonfly saves reciprocal links without either lead flag. The facing
    // and physical halves below are sufficient to resolve their inventories.
    if (!items.supports_pairs_without_lead() || first_lead.is_some() || second_lead.is_some())
        && first_lead.unwrap_or_default() == second_lead.unwrap_or_default()
    {
        return Err("paired chest must have one lead".into());
    }
    if first_state.to_block().id != Block::CHEST.id || second_state.to_block().id != Block::CHEST.id
    {
        return Err("block state does not match the container type".into());
    }
    let mut first = ChestLikeProperties::from_state_id(first_state);
    let mut second = ChestLikeProperties::from_state_id(second_state);
    if first.r#type != ChestType::Single
        || second.r#type != ChestType::Single
        || first.facing != second.facing
    {
        return Err("paired chest blocks have incompatible states".into());
    }
    // Reciprocal links have already been checked for adjacency.
    let offset = Vector3::new(pair.0.x - position.0.x, 0, pair.0.z - position.0.z);
    (first.r#type, second.r#type) = if offset == first.facing.rotate_clockwise().to_offset() {
        (ChestType::Left, ChestType::Right)
    } else if offset == first.facing.rotate_counter_clockwise().to_offset() {
        (ChestType::Right, ChestType::Left)
    } else {
        return Err("paired chest blocks are not side by side".into());
    };

    let first_entity = convert_contents(
        saved,
        &SavedContainer::CHEST,
        position,
        terrain,
        items,
        true,
    )?;
    let second_entity =
        convert_contents(partner, &SavedContainer::CHEST, pair, terrain, items, true)?;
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
