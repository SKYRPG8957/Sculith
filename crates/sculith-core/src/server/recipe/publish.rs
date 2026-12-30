use std::sync::{Arc, atomic::Ordering};

use sculith_inventory::crafting::recipe_provider::RecipeProvider;

use super::{BookUpdate, RecipeManager};
use crate::{entity::player::Player, server::Server};

impl RecipeManager {
    pub(crate) fn finish_initial_sync(&self, player: &Player, sent: u64) {
        // The registry may have changed between serializing the login packet
        // and publishing this player in the server's online list.
        player.recipe_revision.store(sent, Ordering::Release);
        if sent != self.recipe_revision() {
            self.changed.store(true, Ordering::Release);
        }
    }
}

impl Server {
    /// Coalesce registrations within a tick. Never call an outgoing packet
    /// listener from the plugin's registration hook or under the registry lock.
    pub(in crate::server) fn publish_recipe_changes(self: &Arc<Self>) {
        let manager = &self.recipe_manager;
        if !manager.changed.load(Ordering::Acquire)
            || manager.publishing.swap(true, Ordering::AcqRel)
        {
            return;
        }
        manager.changed.store(false, Ordering::Release);
        // The world-transfer phase runs immediately after this call. Take
        // membership now, before a player can be between the two world lists.
        let revision = manager.recipe_revision();
        let players = self.get_all_players();
        let server = Arc::clone(self);
        self.spawn_task(async move {
            let manager = &server.recipe_manager;
            let mut update = BookUpdate::refresh();
            for player in players {
                if manager.recipe_revision() != revision {
                    break;
                }
                let sent = player.recipe_revision.load(Ordering::Acquire);
                if sent == u64::MAX || sent == revision || player.client.closed() {
                    continue;
                }
                // /recipe suggestions include active plugins. Refresh once
                // per published revision, including datapack reloads.
                if matches!(
                    player.client.as_ref(),
                    crate::net::ClientPlatform::Bedrock(_)
                ) {
                    server.schedule_player_command_refresh(&player);
                }
                player.sync_inventory_to_client();
                if update.send(&server, &player).is_some() {
                    player.recipe_revision.store(revision, Ordering::Release);
                } else if !player.client.closed() {
                    // A plugin may intentionally cancel this player's packet.
                    // Retrying it every tick would repeat its side effects.
                    tracing::debug!(revision, "Recipe book update was not queued");
                }
                tokio::task::yield_now().await;
            }
            manager.publishing.store(false, Ordering::Release);
        });
    }
}
