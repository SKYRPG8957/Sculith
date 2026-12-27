//! A Java hanging actor projects onto the Bedrock primary block layer.
//! The frame remains the only authoritative, saved and damageable object.
use super::{EntityBase, ItemFrameEntity, Player, map_id};
use crate::{
    block::BlockPlacement, entity::player::ItemUseSnapshot, net::bedrock::BedrockClient,
    plugin::player::player_interact_entity_event::PlayerInteractEntityEvent, server::Server,
    world::World,
};
use sculith_data::{BlockState, item::JavaToBedrockItemMapping, item_stack::ItemStack};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    bedrock::{
        client::{CBlockActorData, CLevelEvent, CUpdateBlock},
        network_item::NetworkItemDescriptor,
    },
    codec::var_int::VarInt,
    java::server::play::ActionType,
};
use sculith_util::{
    Hand,
    math::{boundingbox::BoundingBox, position::BlockPos},
};
use std::sync::Arc;

// assets/bedrock/block_states.nbt, facing_direction 0..5, photo bit clear. The map bit changes the rendered surface.
// These two blocks have no Java block-state equivalent.
const FRAME: [u32; 6] = [
    2_475_575_814,
    2_334_315_807,
    3_887_247_496,
    4_251_498_569,
    4_182_908_482,
    2_387_796_811,
];
const GLOW_FRAME: [u32; 6] = [
    209_894_407,
    1_926_062_766,
    3_439_125_297,
    3_607_057_840,
    350_970_419,
    2_063_999_914,
];

const MAP_FRAME: [u32; 6] = [
    4_205_818_865,
    4_163_036_332,
    3_453_056_187,
    4_266_857_694,
    735_150_253,
    241_396_952,
];
const GLOW_MAP_FRAME: [u32; 6] = [
    1_409_158_516,
    594_507_737,
    2_715_025_990,
    1_050_399_555,
    3_167_387_360,
    3_182_707_925,
];

#[derive(Clone, Copy)]
#[repr(i32)]
pub(super) enum Change {
    Fill = 1040,
    Empty = 1043,
    Rotate = 1044,
}

fn displayed_item(stack: &ItemStack, legacy: bool) -> Option<NbtCompound> {
    if stack.is_empty() {
        return None;
    }
    let id = if legacy {
        stack.item.java_26_3_id()
    } else {
        stack.item.id
    };
    let mapping = JavaToBedrockItemMapping::from_java_item_id(id)?;
    let descriptor = NetworkItemDescriptor::for_protocol(stack, legacy);
    let mut item = NbtCompound::new();
    item.put_string("Name", mapping.bedrock_item.registry_key.into());
    item.put_short(
        "Damage",
        u16::try_from(descriptor.aux_value.0).ok()?.cast_signed(),
    );
    item.put_byte("Count", 1);
    item.put_byte("WasPickedUp", 0);
    let mut tag = descriptor.nbt_data.root_tag;
    if stack.is_damageable() && stack.get_damage() == 0 {
        tag.put_int("Damage", 0);
    }
    if !tag.is_empty() {
        item.put_compound("tag", tag);
    }
    Some(item)
}

impl ItemFrameEntity {
    fn runtime_id(&self) -> u32 {
        let states = match (self.is_glow(), map_id(&self.get_item()).is_some()) {
            (false, false) => FRAME,
            (false, true) => MAP_FRAME,
            (true, false) => GLOW_FRAME,
            (true, true) => GLOW_MAP_FRAME,
        };
        states[usize::from(self.get_facing().to_index())]
    }

    fn block_actor(&self, pos: BlockPos, legacy: bool) -> CBlockActorData {
        let mut data = NbtCompound::new();
        let id = if self.is_glow() {
            "GlowItemFrame"
        } else {
            "ItemFrame"
        };
        data.put_string("id", id.into());
        data.put_int("BlockEntityVersion", 0);
        data.put_int("x", pos.0.x);
        data.put_int("y", pos.0.y);
        data.put_int("z", pos.0.z);
        if let Some(item) = displayed_item(&self.get_item(), legacy) {
            data.put_compound("Item", item);
            data.put_float("ItemRotation", f32::from(self.get_rotation()) * 45.0);
            data.put_float("ItemDropChance", self.get_drop_chance());
        }
        CBlockActorData::new(pos, data)
    }

    fn can_project(&self, world: &World, pos: BlockPos) -> bool {
        !self.entity.is_removed()
            && self.entity.block_pos.load() == pos
            && world
                .get_block_state_id_if_loaded(&pos)
                .is_some_and(|id| id.to_state().is_air())
    }

    pub(super) fn project(&self, client: &BedrockClient) {
        let pos = self.entity.block_pos.load();
        if self.can_project(&self.entity.world.load(), pos) {
            client.try_enqueue_client_packet(&CUpdateBlock::new(pos, self.runtime_id()));
            client.try_enqueue_client_packet(&self.block_actor(pos, !client.uses_26_70_layout()));
            if let Some(image) = self.map_image() {
                image.bedrock(client);
            }
        }
    }

    /// Changing the map bit requires a block update before its new actor data.
    pub(super) fn refresh_map(&self) {
        let world = self.entity.world.load();
        let Some(tracked) = world
            .entity_tracker
            .get_tracked_entity(self.entity.entity_id)
        else {
            return;
        };
        let image = self.map_image();
        let pos = self.entity.block_pos.load();
        let block = self
            .can_project(&world, pos)
            .then(|| CUpdateBlock::new(pos, self.runtime_id()));
        for viewer in tracked.viewers().iter() {
            if let Some(client) = viewer.client.bedrock()
                && let Some(block) = &block
            {
                client.try_enqueue_client_packet(block);
                if let Some(map) = &image {
                    map.bedrock(client);
                }
            }
            if let Some(client) = viewer.client.java()
                && let Some(map) = &image
            {
                map.java(client);
            }
        }
    }

    pub(crate) fn restore_bedrock_block(&self, client: &BedrockClient) {
        let pos = self.entity.block_pos.load();
        let world = self.entity.world.load();
        if let Some(state) = world.get_block_state_id_if_loaded(&pos) {
            client.try_enqueue_client_packet(&CUpdateBlock::new(
                pos,
                BlockState::to_be_network_id(state),
            ));
            if !state.to_state().is_air()
                && let Some(actor) = world.get_block_entity(&pos)
                && let Some(data) = actor.bedrock_block_actor_data(state)
            {
                client.try_enqueue_client_packet(&CBlockActorData::new(pos, data));
            }
        }
    }

    pub(super) fn update_bedrock(&self, change: Change) {
        let world = self.entity.world.load();
        let pos = self.entity.block_pos.load();
        let Some(tracked) = world
            .entity_tracker
            .get_tracked_entity(self.entity.entity_id)
        else {
            return;
        };
        if !tracked.has_bedrock_watchers() || !self.can_project(&world, pos) {
            return;
        }
        let event = CLevelEvent {
            event_id: VarInt(change as i32),
            position: pos.0.to_f64().to_f32_lossy(),
            data: VarInt(0),
        };
        let mut actors = [None, None];
        for viewer in tracked.viewers().iter() {
            if let Some(client) = viewer.client.bedrock() {
                let legacy = !client.uses_26_70_layout();
                let actor = actors[usize::from(legacy)]
                    .get_or_insert_with(|| self.block_actor(pos, legacy));
                client.try_enqueue_client_packet(actor);
                client.try_enqueue_client_packet(&event);
            }
        }
    }

    pub(crate) fn at_block(world: &World, pos: BlockPos) -> Option<Arc<dyn EntityBase>> {
        world
            .get_entities_at_box(&BoundingBox::from_block(&pos))
            .into_iter()
            .find(|actor| {
                let base = actor.get_entity();
                !base.is_removed() && base.block_pos.load() == pos && actor.cast_any().is::<Self>()
            })
    }

    /// A block action needs the same live viewer, reach and event checks as an
    /// entity interaction. Never use a client-supplied runtime ID to find an actor.
    pub(crate) fn handle_bedrock_action(
        client: &BedrockClient,
        player: &Arc<Player>,
        server: &Arc<Server>,
        pos: BlockPos,
        click: Option<(&BlockPlacement, u32)>,
    ) -> bool {
        let world = player.world();
        let Some(target) = Self::at_block(&world, pos) else {
            return false;
        };
        let Some(frame) = target.cast_any().downcast_ref::<Self>() else {
            return false;
        };
        let base = target.get_entity();
        let Some(tracked) = world.entity_tracker.get_tracked_entity(base.entity_id) else {
            return true;
        };
        let visible = || {
            Arc::ptr_eq(&player.world(), &world)
                && world
                    .get_player_by_uuid(player.gameprofile.id)
                    .is_some_and(|p| Arc::ptr_eq(&p, player))
                && tracked.is_seen_by(&player.gameprofile.id)
                && frame.can_project(&world, pos)
        };
        let allowed = || {
            visible()
                && player.has_client_loaded()
                && !player.living_entity.is_dead_or_dying()
                && !player.is_spectator()
                && player.can_interact_with_entity(target.as_ref(), 1.0)
                && world.item_build_access(player, pos).is_some()
        };
        let snapshot = ItemUseSnapshot::new(player, Hand::Right);
        let action = if click.is_some() {
            ActionType::Interact
        } else {
            ActionType::Attack
        };
        if allowed()
            && click.is_none_or(|(placement, id)| {
                (id == 0 || id == frame.runtime_id())
                    && snapshot
                        .block_interaction(player, server, placement)
                        .is_some()
                    && allowed()
            })
        {
            let mut event = PlayerInteractEntityEvent::new(
                player,
                target.clone(),
                action,
                None,
                player.get_entity().is_sneaking(),
            );
            server.plugin_manager.fire_blocking(server, &mut event);
            if !event.cancelled
                && event.action == action
                && Arc::ptr_eq(&event.target, &target)
                && allowed()
                && snapshot.unchanged(player)
            {
                if action == ActionType::Attack {
                    player.attack_from_client(server, &world, &target);
                    return true;
                }
                let mut held = snapshot.stack.clone();
                if frame.use_frame(player, &mut held, Some(Hand::Right)) {
                    return true;
                }
            }
        }
        if visible() {
            frame.project(client);
            if click.is_some() {
                snapshot.correct(player);
            }
        }
        true
    }

    pub(crate) fn is_frame_runtime(id: u32) -> bool {
        FRAME.contains(&id)
            || GLOW_FRAME.contains(&id)
            || MAP_FRAME.contains(&id)
            || GLOW_MAP_FRAME.contains(&id)
    }
}
