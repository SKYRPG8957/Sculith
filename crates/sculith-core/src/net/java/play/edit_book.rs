#[allow(clippy::wildcard_imports)]
use super::*;

fn editable_book(inventory: &PlayerInventory, raw_slot: i32) -> Option<(usize, ItemStack)> {
    let slot = usize::try_from(raw_slot).ok()?;
    if !PlayerInventory::is_valid_hotbar_index(slot) && slot != PlayerInventory::OFF_HAND_SLOT {
        return None;
    }
    let book = inventory.get_slot(slot);
    (book.item.id == Item::WRITABLE_BOOK.id && book.item_count == 1).then_some((slot, book))
}

fn edited_book(
    original: &ItemStack,
    pages: Vec<String>,
    title: Option<String>,
    author: &str,
) -> ItemStack {
    let mut book = original.clone();
    book.patch.retain(|(kind, _)| {
        !matches!(
            kind,
            DataComponent::WritableBookContent | DataComponent::WrittenBookContent
        )
    });
    if let Some(title) = title {
        book.item = &Item::WRITTEN_BOOK;
        let content = WrittenBookContentImpl {
            title,
            author: author.to_owned(),
            generation: 0,
            pages: pages.into_iter().map(TextComponent::text).collect(),
            resolved: false,
        };
        book.patch
            .push((DataComponent::WrittenBookContent, Some(content.to_dyn())));
    } else {
        book.set_data_component(WritableBookContentImpl { pages });
    }
    book
}

impl JavaClient {
    pub fn handle_edit_book(&self, player: &Player, packet: &SEditBook<'_>) {
        let inventory = player.inventory();
        let Some((slot, original)) = editable_book(inventory, packet.slot.0) else {
            return;
        };

        let mut pages: Vec<String> = packet.pages.iter().map(|p| (*p).to_string()).collect();
        let mut title = packet.title.map(std::string::ToString::to_string);
        let signing = title.is_some();

        if let Some(player_arc) = player.world().get_player_by_uuid(player.gameprofile.id)
            && let Some(server) = player.world().server.upgrade()
        {
            let mut event =
                crate::plugin::api::events::player::player_edit_book::PlayerEditBookEvent {
                    player: player_arc,
                    slot: slot as u32,
                    pages: pages.clone(),
                    title: title.clone(),
                    signing,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                player.sync_hand_slot(slot, inventory.get_slot(slot));
                return;
            }
            pages = event.pages;
            title = event.title;
        }

        let updated = edited_book(&original, pages, title, &player.gameprofile.name);
        // The edit event may have replaced the book or changed the selected hand.
        if !inventory.replace_slot_if_unchanged(slot, &original, updated) {
            debug!("Discarded a book edit after the slot changed");
        }
        player.sync_hand_slot(slot, inventory.get_slot(slot));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Item, ItemStack, PlayerInventory, TextComponent, WritableBookContentImpl,
        WrittenBookContentImpl, editable_book, edited_book,
    };
    use sculith_data::data_component_impl::CustomNameImpl;
    use sculith_inventory::{build_equipment_slots, entity_equipment::EntityEquipment};
    use std::sync::{Arc, Mutex};

    fn inventory() -> PlayerInventory {
        PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        )
    }

    #[test]
    fn edits_follow_the_original_slot_even_after_switching_hands() {
        let inventory = inventory();
        inventory.set_slot(0, ItemStack::new(1, &Item::APPLE));
        for raw in [8, 40] {
            let mut book = ItemStack::new(1, &Item::WRITABLE_BOOK);
            book.set_data_component(CustomNameImpl {
                name: TextComponent::text("Diary"),
            });
            inventory.set_slot(raw as usize, book.clone());
            let target = editable_book(&inventory, raw);
            assert!(target.is_some());
            if let Some((slot, original)) = target {
                let draft = edited_book(&original, vec!["draft".to_owned()], None, "Alex");
                assert!(
                    draft
                        .get_data_component::<WritableBookContentImpl>()
                        .is_some_and(|data| data.pages == ["draft"])
                );
                let signed = edited_book(
                    &draft,
                    vec!["final".to_owned()],
                    Some("Travel".to_owned()),
                    "Alex",
                );
                inventory.set_selected_slot(1);
                assert!(inventory.replace_slot_if_unchanged(slot, &original, signed));
                let result = inventory.get_slot(slot);
                assert_eq!(result.item.id, Item::WRITTEN_BOOK.id);
                assert!(
                    result
                        .get_data_component::<WritableBookContentImpl>()
                        .is_none()
                );
                assert!(
                    result
                        .get_data_component::<CustomNameImpl>()
                        .is_some_and(|data| data.name == TextComponent::text("Diary"))
                );
                assert!(
                    result
                        .get_data_component::<WrittenBookContentImpl>()
                        .is_some_and(|data| data.title == "Travel"
                            && data.author == "Alex"
                            && data.pages == [TextComponent::text("final")])
                );
                assert!(editable_book(&inventory, raw).is_none());
            }
        }
        assert_eq!(inventory.get_slot(0).item.id, Item::APPLE.id);
        assert!(inventory.get_slot(1).is_empty());
    }

    #[test]
    fn ignores_storage_slots_and_replaced_books() {
        let inventory = inventory();
        let book = ItemStack::new(1, &Item::WRITABLE_BOOK);
        inventory.set_slot(9, book.clone());
        for raw in [-1, 9, 39, 41] {
            assert!(editable_book(&inventory, raw).is_none());
        }
        inventory.set_slot(2, book.clone());
        let edit = edited_book(&book, Vec::new(), Some("Story".to_owned()), "Alex");
        let other = ItemStack::new(1, &Item::WRITABLE_BOOK);
        inventory.set_slot(2, other.clone());
        assert!(!inventory.replace_slot_if_unchanged(2, &book, edit));
        assert_eq!(inventory.get_slot(2).uid, other.uid);
    }
}
