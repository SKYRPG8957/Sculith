use super::{BedrockBlockActorBuilder, VaultBlockEntity, bedrock_item_name};
use rustc_hash::FxHashSet;
use sculith_data::item_stack::ItemStack;
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use std::sync::{Arc, Weak};

impl VaultBlockEntity {
    fn public_shared(raw: &NbtCompound, content: Option<&crate::content::Content>) -> NbtCompound {
        let mut data = NbtCompound::new();
        if let Some(content) = content
            && let Some(item) = raw
                .get_compound("display_item")
                .and_then(ItemStack::read_item_stack)
            && !item.is_empty()
            && content.item(item.item)
        {
            let mut display = NbtCompound::new();
            item.write_item_stack(&mut display);
            data.put_compound("display_item", display);
        }
        if let Some(players) = raw.get_list("connected_players") {
            let ids = players
                .iter()
                .take(usize::from(u16::MAX))
                .filter_map(NbtTag::extract_uuid)
                .map(NbtTag::uuid)
                .collect();
            data.put_list("connected_players", ids);
        }
        if let Some(range) = raw
            .get_double("connected_particles_range")
            .or_else(|| raw.get_float("connected_particles_range").map(f64::from))
            .filter(|range| range.is_finite() && (0.0..=f64::from(f32::MAX)).contains(range))
        {
            data.put_double("connected_particles_range", range);
        }
        data
    }

    pub(crate) fn public_nbt(
        saved: &NbtCompound,
        content: Option<&crate::content::Content>,
    ) -> NbtCompound {
        let mut data = NbtCompound::new();
        if let Some(shared) = saved.get_compound("shared_data") {
            data.put_compound("shared_data", Self::public_shared(shared, content));
        }
        data
    }

    // A module switch hides the display without erasing queued rewards.
    pub(super) fn visible_data(&self) -> Option<NbtCompound> {
        let shared = self.shared_data.try_lock().ok()?;
        let Some(raw) = shared.as_ref() else {
            return Some(NbtCompound::new());
        };
        let server = self
            .world
            .get()
            .and_then(Weak::upgrade)
            .and_then(|world| world.server.upgrade());
        Some(Self::public_shared(
            raw,
            server.as_ref().map(|server| server.content.as_ref()),
        ))
    }

    pub(super) fn bedrock_preview(&self) -> Option<NbtCompound> {
        let data = self.visible_data()?;
        let mut item = NbtCompound::new();
        if let Some(stack) = data
            .get_compound("display_item")
            .and_then(ItemStack::read_item_stack)
            && !stack.is_empty()
        {
            item.put_string("Name", bedrock_item_name(stack.item.registry_key));
            item.put_byte("Count", stack.item_count as i8);
            item.put_short("Damage", 0);
        }
        let range = data.get_double("connected_particles_range").unwrap_or(4.5) as f32;

        // Java stores UUIDs. Bedrock uses current actor IDs in the same world.
        // Never copy these IDs into the disk queue or carry stale sessions across reloads.
        let mut connected = Vec::new();
        if let Some(world) = self.world.get().and_then(Weak::upgrade)
            && let Some(players) = data.get_list("connected_players")
        {
            let mut seen = FxHashSet::default();
            let rewards = self.rewarded_players.try_lock().ok()?;
            for id in players.iter().filter_map(NbtTag::extract_uuid) {
                if !rewards.contains(&id)
                    && let Some(player) = world.get_player_by_uuid(id)
                    && Arc::ptr_eq(&world, &player.world())
                    && player.living_entity.is_alive()
                    && !player.is_spectator()
                    && seen.insert(player.entity_id())
                {
                    connected.push(NbtTag::Long(i64::from(player.entity_id())));
                }
            }
        }
        // Keep the position for chunk block-actor lists. These three fields
        // are top-level in Bedrock, unlike Java's shared_data compound.
        Some(
            BedrockBlockActorBuilder::new("Vault", self.position)
                .movable(false)
                .put_compound("display_item", item)
                .put_list("connected_players", connected)
                .put_float("connected_particle_range", range)
                .finish(),
        )
    }
}
