use super::{Arc, JavaClient, Player, ScreenHandler};
use crate::block::entities::beacon::BeaconBlockEntity;
use sculith_inventory::beacon_screen_handler::BeaconScreenHandler;
use sculith_protocol::java::server::play::SSetBeacon;

impl JavaClient {
    pub fn handle_set_beacon(&self, player: &Arc<Player>, packet: &SSetBeacon) {
        let current = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut screen = current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(menu) = screen.as_any_mut().downcast_mut::<BeaconScreenHandler>() else {
            return;
        };

        // The packet carries optional registry IDs, unlike the one-based menu properties.
        BeaconBlockEntity::confirm_effects(
            player,
            menu,
            packet.primary_effect.map(|id| id.0),
            packet.secondary_effect.map(|id| id.0),
        );
        menu.sync_state();
    }
}
