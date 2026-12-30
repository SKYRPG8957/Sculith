//! Resolve plugin sound selectors without changing user-authored namespaces.

use super::{SharedResources, SoundMapping};
use sculith_data::sound::{Sound, event_paths};
use std::{collections::HashMap, sync::LazyLock};

// Registry names contain both separators. Replacing every underscore in a
// Bukkit name cannot recover e.g. entity.experience_orb.pickup.
static ALIASES: LazyLock<HashMap<String, &'static str>> = LazyLock::new(|| {
    event_paths()
        .map(|path| (path.replace('.', "_").to_ascii_uppercase(), path))
        .collect()
});

fn alias(path: &str) -> Option<&'static str> {
    if path.as_bytes().first().is_some_and(u8::is_ascii_uppercase) {
        ALIASES.get(path).copied()
    } else {
        None
    }
}

pub fn java_name(name: String) -> String {
    alias(name.strip_prefix("minecraft:").unwrap_or(&name))
        .map_or(name, |path| format!("minecraft:{path}"))
}

pub fn bedrock_event(world: &crate::world::World, name: &str) -> Option<String> {
    let server = world.server.upgrade();
    let shared = server.as_ref().and_then(|s| s.shared_resources.as_deref());
    bedrock_name(shared, name).map(str::to_owned)
}

pub(super) fn bedrock_name<'a>(shared: Option<&'a SharedResources>, name: &str) -> Option<&'a str> {
    binding(shared.map_or(&[], |pack| pack.sounds.as_slice()), name)
}

fn binding<'a>(sounds: &'a [SoundMapping], name: &str) -> Option<&'a str> {
    if let Some(binding) = sounds.iter().find(|entry| entry.java == name) {
        return Some(&binding.bedrock);
    }
    let path = name.strip_prefix("minecraft:").unwrap_or(name);
    let path = alias(path).unwrap_or(path);
    let sound = Sound::from_name(path);
    // An authored override of the default namespace takes priority for every
    // spelling of the same registered event, including typed plugin calls.
    sounds
        .iter()
        .find(|entry| entry.java.strip_prefix("minecraft:") == Some(path))
        .filter(|_| sound.is_some() || event_paths().any(|name| name == path))
        .map(|entry| entry.bedrock.as_str())
        .or_else(|| sound.and_then(vanilla_bedrock))
}

// Named PlaySound events present in both Mojang/bedrock-samples resource
// packs v1.26.60.5 and v1.26.70.3 (sounds/sound_definitions.json). These
// are not LevelSoundEvent keys. Do not invent aliases for other events.
const fn vanilla_bedrock(sound: Sound) -> Option<&'static str> {
    Some(match sound {
        Sound::BlockAmethystBlockResonate => "resonate.amethyst_block",
        Sound::EntityExperienceOrbPickup => "random.orb",
        Sound::EntityPlayerLevelup => "random.levelup",
        Sound::UiButtonClick => "random.click",
        Sound::EntityItemPickup => "random.pop",
        Sound::EntityItemBreak => "random.break",
        Sound::ItemTotemUse => "random.totem",
        Sound::EntityGenericExplode => "random.explode",
        Sound::EntityTntPrimed => "random.fuse",
        Sound::EntityArrowShoot => "random.bow",
        Sound::EntityArrowHit => "random.bowhit",
        Sound::BlockAnvilUse => "random.anvil_use",
        Sound::BlockAnvilLand => "random.anvil_land",
        Sound::BlockChestOpen => "random.chestopen",
        Sound::BlockChestClose => "random.chestclosed",
        Sound::BlockEnderChestOpen => "random.enderchestopen",
        Sound::BlockEnderChestClose => "random.enderchestclosed",
        Sound::BlockBrewingStandBrew => "random.potion.brewed",
        Sound::BlockBellUse => "block.bell.hit",
        Sound::BlockNoteBlockBasedrum => "note.bd",
        Sound::BlockNoteBlockBass => "note.bass",
        Sound::BlockNoteBlockBell => "note.bell",
        Sound::BlockNoteBlockChime => "note.chime",
        Sound::BlockNoteBlockFlute => "note.flute",
        Sound::BlockNoteBlockGuitar => "note.guitar",
        Sound::BlockNoteBlockHarp => "note.harp",
        Sound::BlockNoteBlockHat => "note.hat",
        Sound::BlockNoteBlockPling => "note.pling",
        Sound::BlockNoteBlockSnare => "note.snare",
        Sound::BlockNoteBlockTrumpet => "note.trumpet",
        Sound::BlockNoteBlockTrumpetExposed => "note.trumpet_exposed",
        Sound::BlockNoteBlockTrumpetOxidized => "note.trumpet_oxidized",
        Sound::BlockNoteBlockTrumpetWeathered => "note.trumpet_weathered",
        Sound::BlockNoteBlockXylophone => "note.xylophone",
        Sound::BlockNoteBlockIronXylophone => "note.iron_xylophone",
        Sound::BlockNoteBlockCowBell => "note.cow_bell",
        Sound::BlockNoteBlockDidgeridoo => "note.didgeridoo",
        Sound::BlockNoteBlockBit => "note.bit",
        Sound::BlockNoteBlockBanjo => "note.banjo",
        Sound::EntityAllayAmbientWithItem => "mob.allay.idle_holding",
        Sound::EntityAllayAmbientWithoutItem => "mob.allay.idle",
        Sound::EntityAllayDeath => "mob.allay.death",
        Sound::EntityAllayHurt => "mob.allay.hurt",
        Sound::EntityAllayItemGiven => "mob.allay.item_given",
        Sound::EntityAllayItemTaken => "mob.allay.item_taken",
        Sound::EntityAllayItemThrown => "mob.allay.item_thrown",
        Sound::EntityVillagerNo => "mob.villager.no",
        Sound::EntityVillagerYes => "mob.villager.yes",
        Sound::EntityWardenSonicBoom => "mob.warden.sonic_boom",
        Sound::EntityWardenSonicCharge => "mob.warden.sonic_charge",
        Sound::EntityGhastWarn => "mob.ghast.charge",
        Sound::EntityGhastShoot => "mob.ghast.fireball",
        Sound::EntityBlazeShoot => "mob.blaze.shoot",
        Sound::EntityFireworkRocketBlast => "firework.blast",
        Sound::EntityFireworkRocketLargeBlast => "firework.large_blast",
        Sound::EntityFireworkRocketLaunch => "firework.launch",
        Sound::EntityFireworkRocketShoot => "firework.shoot",
        Sound::EntityFireworkRocketTwinkle => "firework.twinkle",
        Sound::AmbientCave
        | Sound::UiStonecutterTakeResult
        | Sound::UiLoomSelectPattern
        | Sound::UiLoomTakeResult
        | Sound::ItemShieldBlock
        | Sound::ItemTridentHit
        | Sound::ItemTridentHitGround
        | Sound::ItemTridentReturn
        | Sound::ItemTridentRiptide1
        | Sound::ItemTridentRiptide2
        | Sound::ItemTridentRiptide3
        | Sound::ItemTridentThrow
        | Sound::ItemTridentThunder => sound.to_name(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resonance_uses_the_bedrock_play_sound_event() {
        assert_eq!(
            binding(&[], "minecraft:block.amethyst_block.resonate"),
            Some("resonate.amethyst_block")
        );
    }

    #[test]
    fn bukkit_aliases_are_unique_and_round_trip_the_registry() {
        assert_eq!(ALIASES.len(), event_paths().count());
        for &sound in Sound::slice() {
            let path = sound.to_name();
            let alias = path.replace('.', "_").to_ascii_uppercase();
            assert_eq!(java_name(alias.clone()), format!("minecraft:{path}"));
            assert_eq!(
                java_name(format!("minecraft:{alias}")),
                format!("minecraft:{path}")
            );
            assert_eq!(binding(&[], &alias), vanilla_bedrock(sound));
        }
    }

    #[test]
    fn newer_events_preserve_word_boundaries_and_pack_overrides() {
        let overrides = [SoundMapping {
            java: "minecraft:entity.chicken_picky.step".into(),
            bedrock: "pack.chicken.step".into(),
            file: String::new(),
        }];
        for selector in [
            "ENTITY_CHICKEN_PICKY_STEP",
            "minecraft:ENTITY_CHICKEN_PICKY_STEP",
        ] {
            assert_eq!(java_name(selector.to_owned()), overrides[0].java);
            assert_eq!(binding(&overrides, selector), Some("pack.chicken.step"));
            assert_eq!(binding(&[], selector), None);
        }
        assert_eq!(
            java_name("ENTITY_FROSTBITE_AMBIENT".to_owned()),
            "minecraft:entity.frostbite.ambient"
        );
        assert_eq!(binding(&overrides, "other:entity.chicken_picky.step"), None);
    }

    #[test]
    fn unregistered_pack_keys_only_match_the_authored_name() {
        let overrides = [SoundMapping {
            java: "minecraft:custom.exp_gain".into(),
            bedrock: "pack.exp".into(),
            file: String::new(),
        }];
        assert_eq!(
            binding(&overrides, "minecraft:custom.exp_gain"),
            Some("pack.exp")
        );
        assert_eq!(binding(&overrides, "custom.exp_gain"), None);
        assert_eq!(binding(&overrides, "CUSTOM_EXP_GAIN"), None);
    }

    #[test]
    fn custom_identifiers_and_pack_overrides_win_over_builtin_aliases() {
        let sounds = [
            SoundMapping {
                java: "custom:entity.experience_orb.pickup".into(),
                bedrock: "guild.xp_tick".into(),
                file: String::new(),
            },
            SoundMapping {
                java: "minecraft:entity.experience_orb.pickup".into(),
                bedrock: "override.xp_tick".into(),
                file: String::new(),
            },
        ];
        for name in [
            "entity.experience_orb.pickup",
            "minecraft:entity.experience_orb.pickup",
            "ENTITY_EXPERIENCE_ORB_PICKUP",
            "minecraft:ENTITY_EXPERIENCE_ORB_PICKUP",
        ] {
            assert_eq!(binding(&[], name), Some("random.orb"));
            assert_eq!(binding(&sounds, name), Some("override.xp_tick"));
        }
        let custom = "custom:entity.experience_orb.pickup";
        assert_eq!(binding(&sounds, custom), Some("guild.xp_tick"));
        for name in [
            custom,
            "custom:ENTITY_EXPERIENCE_ORB_PICKUP",
            "guild:ui.some_event/pick_up",
            "minecraft:some_pack.event_name",
            "entity_experience_orb_pickup",
            "random.orb",
        ] {
            assert_eq!(java_name(name.to_owned()), name);
            assert_eq!(binding(&[], name), None);
        }
    }
}
