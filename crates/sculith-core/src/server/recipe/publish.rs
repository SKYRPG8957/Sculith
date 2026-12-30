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
        // An independent world can still be moving a player between lists.
        // Transfers hold a read guard through both edits. If one is in flight,
        // leave the update pending instead of blocking the ticker or missing it.
        let membership = match self.admission_closed.try_write() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                manager.publishing.store(false, Ordering::Release);
                return;
            }
        };
        manager.changed.store(false, Ordering::Release);
        let revision = manager.recipe_revision();
        let players = self.get_all_players();
        drop(membership);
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

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, atomic::Ordering},
        time::{Duration, Instant},
    };

    use crate::{
        net::bedrock::play_input_session,
        server::{tick_observation::WorldTickRates, world_scheduler::WorldScheduler},
    };
    use sculith_inventory::crafting::recipe_provider::RecipeProvider;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn independent_world_retries_a_book_change_during_transfer()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        let rates = WorldTickRates::register(&server, Instant::now());
        let mut scheduler = WorldScheduler::new(rates.rates.clone());
        let recipes = &server.recipe_manager;
        recipes.finish_initial_sync(&player, recipes.recipe_revision());
        recipes.clear();
        let revision = recipes.recipe_revision();
        let retained = {
            let _transfer = server.player_admission_state();
            scheduler.maintain(&server);
            assert!(recipes.changed.load(Ordering::Acquire));
            assert!(!recipes.publishing.load(Ordering::Acquire));
            player.recipe_revision.load(Ordering::Acquire)
        };
        assert_ne!(retained, revision);
        scheduler.maintain(&server);
        assert!(!recipes.changed.load(Ordering::Acquire));
        tokio::time::timeout(Duration::from_secs(10), async {
            while recipes.publishing.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await?;
        assert_eq!(player.recipe_revision.load(Ordering::Acquire), revision);
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        server.stop();
        Ok(())
    }
}
