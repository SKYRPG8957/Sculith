//! Map pixels belong to the map, but delivery belongs to each viewer. A second
//! player joining with a copy must still receive a full image.
use super::Player;
use crate::{
    entity::decoration::item_frame::ItemFrameEntity,
    net::{bedrock::BedrockClient, java::JavaClient},
    server::Server,
    world::map::{MapData, MapDecoration, decoration_coordinate},
};
use sculith_data::{
    data_component_impl::MapIdImpl, dimension::Dimension, item_stack::ItemStack,
    map_decoration::MapDecorationType as Kind,
};
use sculith_protocol::{
    bedrock::client::{CClientBoundMapItemData, MapMarker},
    codec::var_int::VarInt,
    java::client::play::{CMapItemData, MapIcon, MapPatch},
};
use sculith_util::{Hand, math::position::BlockPos, text::TextComponent};
use std::sync::{Mutex, PoisonError, atomic::Ordering};

#[derive(Default)]
pub(super) struct MapViews {
    sent: Mutex<[Option<(i32, u64)>; 2]>,
    requests: Mutex<(i32, Vec<i32>)>,
}

impl MapViews {
    fn request(&self, tick: i32, id: i32) -> bool {
        let mut budget = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        if tick.wrapping_sub(budget.0) >= 10 {
            budget.0 = tick;
            budget.1.clear();
        }
        if budget.1.len() >= 8 || budget.1.contains(&id) {
            return false;
        }
        budget.1.push(id);
        true
    }
}

pub fn map_id(stack: &ItemStack) -> Option<i32> {
    if stack.is_empty() || !stack.item.registry_key.ends_with("_map") {
        return None;
    }
    stack
        .get_data_component::<MapIdImpl>()
        .map(|v| v.id)
        .filter(|&id| id >= 0)
}

struct Cursor {
    actor: i64,
    kind: &'static Kind,
    x: i8,
    z: i8,
    rotation: i8,
}

impl Cursor {
    fn new(player: &Player, map: &MapData) -> Option<Self> {
        if !map.belongs_to(&player.world()) {
            return None;
        }
        let pos = player.position();
        let size = f64::from(1i32 << map.scale);
        let x = ((pos.x - f64::from(map.center_x)) / size) as f32;
        let z = ((pos.z - f64::from(map.center_z)) / size) as f32;
        let max = x.abs().max(z.abs());
        let kind = if max >= 320. {
            &Kind::PLAYER_OFF_LIMITS
        } else if max > 63. {
            &Kind::PLAYER_OFF_MAP
        } else {
            &Kind::PLAYER
        };
        let entity = &player.living_entity.entity;
        let rotation = if kind.id == Kind::PLAYER.id {
            (entity.yaw.load() * 16. / 360.).round() as i32 as i8
        } else {
            0
        };
        Some(Self {
            actor: i64::from(entity.entity_id),
            kind,
            x: decoration_coordinate(x),
            z: decoration_coordinate(z),
            rotation,
        })
    }
}

/// Immutable snapshot. No map or inventory guard crosses a network write.
pub struct MapImage {
    id: i32,
    scale: i8,
    locked: bool,
    dimension: u8,
    origin: BlockPos,
    decorations: Vec<MapDecoration>,
    cursor: Option<Cursor>,
    colors: Option<Box<[u8; 128 * 128]>>,
}

impl MapImage {
    fn snapshot(id: i32, map: &MapData, cursor: Option<Cursor>, colors: bool) -> Self {
        let dimension = if map.dimension == Dimension::THE_NETHER {
            1
        } else if map.dimension == Dimension::THE_END {
            2
        } else {
            0
        };
        let mut decorations = Vec::new();
        for source in map.decorations.iter().take(255) {
            let mut marker = source.clone();
            if marker.display_name.as_ref().is_some_and(|s| s.len() > 512) {
                marker.display_name = None;
            }
            decorations.push(marker);
        }
        Self {
            id,
            scale: map.scale,
            locked: map.locked,
            dimension,
            origin: BlockPos::new(map.center_x, 0, map.center_z),
            decorations,
            cursor,
            colors: colors.then(|| map.colors.clone()),
        }
    }

    pub(crate) fn for_frame(server: &Server, stack: &ItemStack) -> Option<Self> {
        let id = map_id(stack)?;
        if !server.content.item(stack.item) {
            return None;
        }
        let entry = server.map_manager.get_map(id)?;
        let data = entry.lock().unwrap_or_else(PoisonError::into_inner);
        if !(0..=4).contains(&data.scale) {
            return None;
        }
        Some(Self::snapshot(id, &data, None, true))
    }

    pub(crate) fn bedrock(&self, client: &BedrockClient) -> bool {
        let mut markers = Vec::new();
        if let Some(c) = &self.cursor {
            markers.push(MapMarker {
                actor_id: Some(c.actor),
                kind: c.kind,
                rotation: c.rotation,
                x: c.x,
                z: c.z,
                label: String::new(),
            });
        }
        for d in &self.decorations {
            if let Some(kind) = u32::try_from(d.icon_type).ok().and_then(Kind::from_id) {
                markers.push(MapMarker {
                    actor_id: None,
                    kind,
                    rotation: d.direction,
                    x: d.x,
                    z: d.z,
                    label: d.display_name.clone().unwrap_or_default(),
                });
            }
        }
        let packet = CClientBoundMapItemData {
            map_id: self.id,
            dimension: self.dimension,
            origin: self.origin,
            locked: self.locked,
            scale: self.scale as u8,
            markers: &markers,
            colors: self.colors.as_deref(),
        };
        client
            .serialize_packet(&packet)
            .is_ok_and(|bytes| client.try_enqueue_packet_data(bytes))
    }

    pub(crate) fn java(&self, client: &JavaClient) -> bool {
        let mut icons = Vec::new();
        if let Some(c) = &self.cursor {
            icons.push(MapIcon {
                icon_type: VarInt(c.kind.id as i32),
                x: c.x,
                z: c.z,
                direction: c.rotation.rem_euclid(16),
                display_name: None,
            });
        }
        for d in &self.decorations {
            icons.push(MapIcon {
                icon_type: VarInt(d.icon_type),
                x: d.x,
                z: d.z,
                direction: d.direction,
                display_name: d
                    .display_name
                    .as_ref()
                    .map(|s| TextComponent::text(s.clone())),
            });
        }
        let data = self.colors.as_deref().map(|pixels| MapPatch {
            columns: 128,
            rows: 128,
            x: 0,
            z: 0,
            data: pixels,
        });
        let packet = CMapItemData {
            map_id: VarInt(self.id),
            scale: self.scale,
            tracking_position: true,
            locked: self.locked,
            icons: Some(&icons),
            data,
        };
        let Ok(bytes) = client.serialize_packet(&packet) else {
            return false;
        };
        if self.colors.is_some() {
            // A rejected first image must not advance the per-hand revision.
            client.try_enqueue_filtered(bytes)
        } else {
            client.try_enqueue_packet_data(bytes)
        }
    }
}

impl Player {
    // Both clients share a single marker list per map ID. When two copies
    // disagree, clear the player cursor on both rather than reveal a position
    // on a non-locator copy. Keep landmarks, pixels and the actual ID intact.
    fn held_maps(&self, server: &Server) -> [Option<(i32, bool)>; 2] {
        let mut hands = Hand::all().map(|hand| {
            let stack = self.inventory().get_stack_in_hand(hand);
            let id = map_id(&stack)?;
            server
                .content
                .item(stack.item)
                .then(|| (id, stack.map_tracks_players()))
        });
        if let [Some((id, first)), Some((other, second))] = hands
            && id == other
        {
            hands = [Some((id, first && second)), None];
        }
        hands
    }

    pub fn tick_maps(&self, server: &Server) {
        self.tick_inventory_item_components(server);
        let tick = self.tick_counter.load(Ordering::Relaxed);
        for (index, held) in self.held_maps(server).into_iter().enumerate() {
            let Some((id, tracking)) = held else {
                self.map_views
                    .sent
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)[index] = None;
                continue;
            };
            // Real map IDs are non-negative. Reserve negative cache keys for
            // non-locators so a hand swap clears old markers on the very next tick.
            let view_key = if tracking { id } else { !id };
            let Some(entry) = server.map_manager.get_map(id) else {
                continue;
            };
            let Ok(mut map) = entry.try_lock() else {
                continue;
            };
            if !(0..=4).contains(&map.scale) {
                continue;
            }
            map.update(self);
            let last = self
                .map_views
                .sent
                .lock()
                .unwrap_or_else(PoisonError::into_inner)[index];
            if last.is_some_and(|(key, _)| key == view_key) && tick.rem_euclid(10) != 0 {
                continue;
            }
            let rev = (view_key, map.image_revision);
            let cursor = if tracking {
                Cursor::new(self, &map)
            } else {
                None
            };
            let image = MapImage::snapshot(id, &map, cursor, last != Some(rev));
            drop(map);
            let sent = self.client.bedrock().map_or_else(
                || self.client.java().is_some_and(|client| image.java(client)),
                |client| image.bedrock(client),
            );
            if sent {
                self.map_views
                    .sent
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)[index] = Some(rev);
            }
        }
    }

    pub(crate) fn request_bedrock_map(&self, server: &Server, client: &BedrockClient, id: i32) {
        if !self
            .map_views
            .request(self.tick_counter.load(Ordering::Relaxed), id)
        {
            return;
        }
        let Some(entry) = server.map_manager.get_map(id) else {
            return;
        };
        let held = self
            .held_maps(server)
            .into_iter()
            .flatten()
            .find_map(|(key, track)| (key == id).then_some(track));
        if held.is_none() {
            let mut visible = false;
            self.world()
                .entity_tracker
                .for_each_entity_tracked_by(self, |e| {
                    if !visible && let Some(frame) = e.cast_any().downcast_ref::<ItemFrameEntity>()
                    {
                        let stack = frame.get_item();
                        visible = map_id(&stack) == Some(id) && server.content.item(stack.item);
                    }
                });
            if !visible {
                return;
            }
        }
        let map = entry.lock().unwrap_or_else(PoisonError::into_inner);
        if !(0..=4).contains(&map.scale) {
            return;
        }
        let cursor = if held == Some(true) {
            Cursor::new(self, &map)
        } else {
            None
        };
        let image = MapImage::snapshot(id, &map, cursor, true);
        drop(map);
        image.bedrock(client);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::item::Item;
    #[test]
    fn ordinary_and_explorer_maps_require_an_explicit_map_id() {
        for item in [
            &Item::FILLED_MAP,
            &Item::DESERT_VILLAGE_MAP,
            &Item::BURIED_TREASURE_MAP,
        ] {
            let mut map = ItemStack::new(1, item);
            assert_eq!(map_id(&map), None);
            map.set_data_component(MapIdImpl { id: 19 });
            assert_eq!(map_id(&map), Some(19));
            map.set_data_component(MapIdImpl { id: -1 });
            assert_eq!(map_id(&map), None);
        }
    }
    #[test]
    fn repeated_map_requests_share_a_per_viewer_limit() {
        let views = MapViews::default();
        for id in 0..8 {
            assert!(views.request(0, id));
            assert!(!views.request(3, id));
        }
        assert!(!views.request(9, 10));
        assert!(views.request(10, 1));
        assert!(MapViews::default().request(0, 1));
    }
}
