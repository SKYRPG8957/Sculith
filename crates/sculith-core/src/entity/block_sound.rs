use super::EntityBase;
use crate::world::SoundVariant;
use sculith_data::{BlockId, BlockState, sound::Sound};

// These 26.4 sound sets have no entries in the stable 26.3 sound enum.
// Keep the enum for old listeners and send the registered name to new ones.
const fn surface_events(block: BlockId) -> Option<(&'static str, &'static str)> {
    Some(match block {
        BlockId::ICE => ("minecraft:block.ice.step", "minecraft:block.ice.fall"),
        BlockId::BLUE_ICE => (
            "minecraft:block.blue_ice.step",
            "minecraft:block.blue_ice.fall",
        ),
        BlockId::FROSTED_ICE => (
            "minecraft:block.frosted_ice.step",
            "minecraft:block.frosted_ice.fall",
        ),
        BlockId::BRITTLE_ICE => (
            "minecraft:block.brittle_ice.step",
            "minecraft:block.brittle_ice.fall",
        ),
        BlockId::PACKED_ICE
        | BlockId::PACKED_ICE_BRICKS
        | BlockId::CHISELED_PACKED_ICE
        | BlockId::PACKED_ICE_BRICK_STAIRS
        | BlockId::PACKED_ICE_BRICK_SLAB
        | BlockId::PACKED_ICE_BRICK_WALL => (
            "minecraft:block.packed_ice.step",
            "minecraft:block.packed_ice.fall",
        ),
        BlockId::ICICLE => ("minecraft:block.icicle.step", "minecraft:block.icicle.fall"),
        BlockId::ICE_CRYSTAL => (
            "minecraft:block.ice_crystal.step",
            "minecraft:block.ice_crystal.fall",
        ),
        BlockId::CHISELED_SOULSHALE => (
            "minecraft:block.chiseled_soulshale.step",
            "minecraft:block.chiseled_soulshale.fall",
        ),
        _ => return None,
    })
}

pub(super) fn step<E: EntityBase + ?Sized>(actor: &E, state: &BlockState, volume: f32, pitch: f32) {
    let sound = state.get_sound_type();
    play(
        actor,
        surface_events(state.id.to_block().id).map(|events| events.0),
        sound.step_sound,
        sound.volume * volume,
        sound.pitch * pitch,
    );
}

pub(super) fn land(actor: &dyn EntityBase, state: &BlockState) {
    let sound = state.get_sound_type();
    play(
        actor,
        surface_events(state.id.to_block().id).map(|events| events.1),
        sound.fall_sound,
        sound.volume * 0.5,
        sound.pitch * 0.75,
    );
}

fn play<E: EntityBase + ?Sized>(
    actor: &E,
    current: Option<&'static str>,
    fallback: Sound,
    volume: f32,
    pitch: f32,
) {
    let Some(event) = current else {
        actor.play_entity_sound(fallback, volume, pitch);
        return;
    };
    let entity = actor.get_entity();
    if entity.is_silent() {
        return;
    }
    // Players predict their own footsteps and landing sounds locally.
    let category = actor.sound_source();
    entity.world.load().play_versioned_sound_except(
        &entity.pos.load(),
        volume,
        SoundVariant::new(event, category, pitch),
        Some(SoundVariant::new(fallback, category, pitch)),
        actor.get_player(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::java::extra_sound_name;
    use sculith_util::version::JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

    #[test]
    fn winter_surface_events_match_the_listeners_registry() {
        for (id, index) in [
            (BlockId::ICE, 1983),
            (BlockId::BLUE_ICE, 1988),
            (BlockId::BRITTLE_ICE, 1993),
            (BlockId::FROSTED_ICE, 1998),
            (BlockId::PACKED_ICE, 2003),
            (BlockId::CHISELED_PACKED_ICE, 2003),
            (BlockId::PACKED_ICE_BRICKS, 2003),
            (BlockId::PACKED_ICE_BRICK_SLAB, 2003),
            (BlockId::PACKED_ICE_BRICK_STAIRS, 2003),
            (BlockId::PACKED_ICE_BRICK_WALL, 2003),
            (BlockId::ICICLE, 2008),
            (BlockId::ICE_CRYSTAL, 2013),
            (BlockId::CHISELED_SOULSHALE, 2018),
        ] {
            for version in [V_26_4, V_26_4_1] {
                assert_eq!(
                    surface_events(id),
                    extra_sound_name(index, version).zip(extra_sound_name(index + 3, version))
                );
            }
            assert_eq!(extra_sound_name(index, V_26_3), None);
        }
        assert_eq!(surface_events(BlockId::CALCITE), None);
        assert_eq!(surface_events(BlockId::STONE), None);
    }
}
