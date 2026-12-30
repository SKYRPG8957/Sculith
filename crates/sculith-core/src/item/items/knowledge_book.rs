use std::any::Any;

use crate::entity::player::{ItemUseSnapshot, Player};
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::server::recipe::BookUpdate;
use sculith_data::data_component_impl::{CustomDataImpl, RecipesImpl};
use sculith_data::item::Item;
use sculith_data::statistic::StatisticCategory;
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_nbt::tag::NbtTag;
use sculith_util::Hand;

pub struct KnowledgeBookItem;
pub struct DiscFragmentItem;

impl ItemMetadata for KnowledgeBookItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::KNOWLEDGE_BOOK.id])
    }
}

impl ItemBehaviour for KnowledgeBookItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(
        &self,
        _item: &Item,
        player: &Player,
        _yaw: f32,
        _pitch: f32,
        hand: Hand,
    ) {
        let snapshot = ItemUseSnapshot::new(player, hand);
        let held = &snapshot.stack;
        let slot_index = match hand {
            Hand::Right => usize::from(player.inventory().get_selected_slot()),
            Hand::Left => PlayerInventory::OFF_HAND_SLOT,
        };
        if held.is_empty() || held.item.id != Item::KNOWLEDGE_BOOK.id {
            return;
        }

        let mut recipe_ids: Vec<String> = held
            .get_data_component::<RecipesImpl>()
            .map(|r| r.recipes.iter().map(ToString::to_string).collect())
            .unwrap_or_default();

        if recipe_ids.is_empty()
            && let Some(custom) = held.get_data_component::<CustomDataImpl>()
            && let Some(list) = custom
                .data
                .get_list("Recipes")
                .or_else(|| custom.data.get_list("recipes"))
        {
            for tag in list {
                if let NbtTag::String(s) = tag {
                    recipe_ids.push(s.to_string());
                }
            }
        }

        if recipe_ids.is_empty() {
            return;
        }

        let Some(server) = player.world().server.upgrade() else {
            return;
        };
        let mut update = BookUpdate::keys(true, recipe_ids.iter().map(String::as_str));
        if update.send(&server, player).is_none() || !snapshot.unchanged(player) {
            snapshot.correct(player);
            return;
        }
        let mut remaining = held.clone();
        remaining.decrement_unless_creative(player.gamemode.load(), 1);
        if !player
            .inventory()
            .replace_slot_if_unchanged(slot_index, held, remaining.clone())
        {
            snapshot.correct(player);
            return;
        }
        player.sync_hand_slot(slot_index, remaining);

        player.increment_stat(
            StatisticCategory::Used,
            i32::from(Item::KNOWLEDGE_BOOK.id),
            1,
        );
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl ItemMetadata for DiscFragmentItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::DISC_FRAGMENT_5.id])
    }
}

impl ItemBehaviour for DiscFragmentItem {
    fn as_any(&self) -> &dyn Any {
        self
    }
}
