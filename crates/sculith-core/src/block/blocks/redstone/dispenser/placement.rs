use super::{
    Block, BlockFlags, BlockStateId, DispenseContext, DispenserBlock, Facing, FacingExt, ItemStack,
    Taggable, WorldEvent, tag,
};
use crate::block::{
    blocks::{
        bed::{BedPlacement, is_bed},
        vertical::{self, VerticalPlacement},
    },
    registry::{BlockRegistry, can_replace_with_other_block},
};
use sculith_data::{
    BlockDirection, Property,
    block_properties::{Half, SlabType},
};

fn facing_for(block: &Block, face: Facing) -> Facing {
    let direction = face.to_block_direction();
    let horizontal = if direction.is_horizontal() {
        direction
    } else {
        BlockDirection::North
    };
    if block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES)
        || block == &Block::END_ROD
        || block == &Block::LIGHTNING_ROD
    {
        face
    } else if block == &Block::DISPENSER
        || block == &Block::DROPPER
        || block == &Block::BARREL
        || block == &Block::PISTON
        || block == &Block::STICKY_PISTON
    {
        Facing::Up
    } else if block == &Block::OBSERVER || (block == &Block::HOPPER && !direction.is_horizontal()) {
        Facing::Down
    } else if block.has_tag(&tag::Block::MINECRAFT_STAIRS)
        || block.has_tag(&tag::Block::MINECRAFT_FENCE_GATES)
        || block.has_tag(&tag::Block::MINECRAFT_DOORS)
        || is_bed(block)
    {
        horizontal.to_facing()
    } else if block.has_tag(&tag::Block::MINECRAFT_ANVIL) {
        horizontal.rotate_clockwise().to_facing()
    } else {
        horizontal.opposite().to_facing()
    }
}

// There is no player look vector here. Horizontal placement looks along
// the nozzle. Vertical placement uses north and clicks the lower/upper face.
fn direction_state(block: &'static Block, face: Facing, water: bool) -> Option<BlockStateId> {
    let default = block.default_state.id;
    let Some(properties) = block.properties(default) else {
        return Some(default);
    };
    let mut props = properties.to_props();
    for prop in &mut props {
        match prop {
            Property::Axis(axis) => *axis = face.to_block_direction().to_axis(),
            Property::Facing(facing) => *facing = facing_for(block, face),
            Property::Half(half) => {
                *half = if face == Facing::Down
                    || (face != Facing::Up && block.has_tag(&tag::Block::MINECRAFT_TRAPDOORS))
                {
                    Half::Top
                } else {
                    Half::Bottom
                };
            }
            Property::SlabType(kind) => {
                *kind = if face == Facing::Down {
                    SlabType::Top
                } else {
                    SlabType::Bottom
                }
            }
            Property::Waterlogged(enabled) => *enabled = water,
            _ => {}
        }
    }
    // Some blocks accept only a subset of the values in a shared enum.
    block.state_from_properties(&props).map(|state| state.id)
}

impl DispenserBlock {
    pub(super) fn place_block(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let Some(block) = Block::from_item_id(item.item.id) else {
            return false;
        };
        if block.is_air() {
            return false;
        }
        let target = Self::target_position(ctx);
        let Some(old) = ctx.world.get_block_state_id_if_loaded(&target) else {
            return false;
        };
        if !can_replace_with_other_block(old.to_block(), old.to_state()) {
            return false;
        }

        let face = if block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES)
            && !ctx.world.get_block_state(&target.down()).is_air()
        {
            Facing::Up
        } else {
            ctx.facing
        };
        let Some(base) = direction_state(block, face, old == Block::WATER.default_state.id) else {
            return false;
        };
        let state = BlockRegistry::apply_block_state_component(block, base, item);
        if state == old
            || !ctx.world.block_registry.can_place_at(
                None,
                Some(ctx.world),
                ctx.world.as_ref(),
                None,
                block,
                state.to_state(),
                &target,
                Some(ctx.facing.to_block_direction()),
                None,
            )
            || !BlockRegistry::placement_is_clear(ctx.world, target, state)
        {
            return false;
        }

        let committed = if vertical::handles(block) {
            let Some(pair) = VerticalPlacement::prepare(ctx.world, target, old, state) else {
                return false;
            };
            let (pos, upper) = pair.upper();
            BlockRegistry::placement_is_clear(ctx.world, pos, upper) && pair.dispense(ctx.world)
        } else if is_bed(block) {
            let Some(pair) = BedPlacement::for_dispenser(ctx.world, target, old, state) else {
                return false;
            };
            BlockRegistry::placement_is_clear(ctx.world, pair.head.position, pair.head.replacement)
                && pair.dispense(ctx.world)
        } else {
            ctx.world
                .set_block_state_if(&target, state, BlockFlags::NOTIFY_ALL, |previous| {
                    previous == old
                })
                .is_some()
        };
        if !committed {
            return false;
        }
        let placed = item.split(1);
        if let Some(block_entity) = ctx.world.get_block_entity(&target) {
            block_entity.apply_item_components(&placed);
        }
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispenser_directions_match_java_placement() -> Result<(), &'static str> {
        use Facing::{Down, East, North, South, Up, West};
        for (block, key, expected) in [
            (&Block::OAK_LOG, "axis", ["y", "y", "z", "z", "x", "x"]),
            (
                &Block::OAK_SLAB,
                "type",
                ["bottom", "top", "bottom", "bottom", "bottom", "bottom"],
            ),
            (
                &Block::OAK_TRAPDOOR,
                "half",
                ["bottom", "top", "top", "top", "top", "top"],
            ),
            (
                &Block::OAK_STAIRS,
                "facing",
                ["north", "north", "north", "south", "west", "east"],
            ),
            (
                &Block::RED_BED,
                "facing",
                ["north", "north", "north", "south", "west", "east"],
            ),
            (
                &Block::OAK_DOOR,
                "facing",
                ["north", "north", "north", "south", "west", "east"],
            ),
            (
                &Block::CHEST,
                "facing",
                ["south", "south", "south", "north", "east", "west"],
            ),
            (
                &Block::SHULKER_BOX,
                "facing",
                ["up", "down", "north", "south", "west", "east"],
            ),
            (
                &Block::HOPPER,
                "facing",
                ["down", "down", "south", "north", "east", "west"],
            ),
            (&Block::PISTON, "facing", ["up"; 6]),
            (&Block::OBSERVER, "facing", ["down"; 6]),
        ] {
            for (face, value) in [Up, Down, North, South, West, East]
                .into_iter()
                .zip(expected)
            {
                let state =
                    direction_state(block, face, false).ok_or("invalid placement direction")?;
                let props = block
                    .properties(state)
                    .ok_or("missing properties")?
                    .to_props();
                let actual = props
                    .iter()
                    .find(|p| p.key().to_str() == key)
                    .ok_or("missing key")?;
                assert_eq!(actual.value_str(), value, "{} {face:?}", block.name);
            }
        }
        let slab = direction_state(&Block::OAK_SLAB, Down, true).ok_or("waterlogged slab")?;
        assert!(slab.to_state().is_waterlogged());
        Ok(())
    }
}
