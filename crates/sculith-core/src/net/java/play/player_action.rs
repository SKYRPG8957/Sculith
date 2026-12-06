#[allow(clippy::wildcard_imports)]
use super::*;

/// Vanilla `ServerPlayerGameMode.handleBlockBreakAction` accepts a finished dig once the
/// break progress reaches 0.7, so a client finish that arrives a little early still counts.
const FINISHED_DIGGING_PROGRESS_THRESHOLD: f32 = 0.7;

impl JavaClient {
    #[expect(clippy::too_many_lines)]
    pub fn handle_player_action(
        &self,
        player: &Arc<Player>,
        player_action: &SPlayerAction,
        server: &Server,
    ) {
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();
        match Status::try_from(player_action.status.0) {
            Ok(status) => match status {
                Status::StartedDigging => {
                    let sequence = player_action.sequence.0;
                    if !player.can_interact_with_block_at(&player_action.position, 1.0) {
                        warn!(
                            "Player {0} tried to interact with block out of reach at {1}",
                            player.gameprofile.name, player_action.position
                        );
                        self.update_sequence(sequence);
                        return;
                    }
                    let position = player_action.position;
                    let entity = &player.get_entity();
                    let world = entity.world.load_full();
                    let (block, state) = world.get_block_and_state(&position);

                    let server_arc = world.server.upgrade();
                    if let Some(server_arc) = &server_arc
                        && let Some(interact_event) =
                            server_arc
                                .plugin_manager
                                .fire_blocking_lazy(server_arc, || {
                                    PlayerInteractEvent::new(
                                        player,
                                        InteractAction::LeftClickBlock,
                                        block,
                                        Some(position),
                                    )
                                })
                    {
                        if !player.is_current_mining_target(&world, position, state.id) {
                            self.reject_block_damage(player, &world, position, sequence);
                            return;
                        }
                        if interact_event.cancelled {
                            player.try_send_client_packet(&CBlockUpdate::new(
                                position,
                                VarInt(i32::from(state.id.as_u16())),
                            ));
                            self.update_sequence(sequence);
                            return;
                        }
                    }

                    let gamemode = player.gamemode.load();
                    let Some(insta_break) = server_arc.as_ref().map_or(Some(false), |server_arc| {
                        player
                            .block_damage_insta_break(server_arc, &world, position, state, gamemode)
                    }) else {
                        self.reject_block_damage(player, &world, position, sequence);
                        return;
                    };
                    let cannot_mine = player.cannot_mine_block(Some(server), block, gamemode);
                    if cannot_mine {
                        player.try_send_client_packet(&CBlockUpdate::new(
                            position,
                            VarInt(i32::from(state.id.as_u16())),
                        ));
                        self.update_sequence(sequence);
                        return;
                    }

                    // TODO: do validation
                    // TODO: Config
                    if gamemode == GameMode::Creative {
                        player.commit_block_break(&world, &position, state, gamemode);
                        self.sync_block_state_to_client(&world, position);
                        self.update_sequence(sequence);
                        return;
                    }
                    player.start_mining_time.store(
                        player.tick_counter.load(Ordering::Relaxed),
                        Ordering::Relaxed,
                    );
                    if !state.is_air() {
                        server
                            .block_registry
                            .attack(&world, block, state, &position, player);
                        let speed = block::calc_block_breaking(player, state, block);
                        let requested_instant = insta_break && speed > 0.0;
                        if requested_instant
                            && !player.is_valid_mining_start(&world, position, state.id, gamemode)
                        {
                            self.reject_block_damage(player, &world, position, sequence);
                            return;
                        }
                        if requested_instant || speed >= 1.0 {
                            let broken_state = if requested_instant {
                                Self::retire_delayed_destroy_at(player, position);
                                state
                            } else {
                                world.get_block_state(&position)
                            };
                            player.commit_block_break(&world, &position, broken_state, gamemode);
                            if !requested_instant || Arc::ptr_eq(&world, &player.world()) {
                                self.sync_block_state_to_client(&world, position);
                            }
                        } else {
                            player.mining.store(true, Ordering::Relaxed);
                            *player
                                .mining_pos
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = position;
                            let progress = (speed * 10.0) as i32;
                            player
                                .current_block_breaking_speed
                                .store(speed.to_bits(), Ordering::Relaxed);
                            world.set_block_breaking(
                                entity,
                                position,
                                BlockBreakingProgress::Start {
                                    stage: progress,
                                    speed,
                                },
                            );
                            player
                                .current_block_destroy_stage
                                .store(progress, Ordering::Relaxed);
                        }
                    }
                    self.update_sequence(sequence);
                }
                Status::CancelledDigging => {
                    if !player.can_interact_with_block_at(&player_action.position, 1.0) {
                        warn!(
                            "Player {0} tried to interact with block out of reach at {1}",
                            player.gameprofile.name, player_action.position
                        );
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }
                    let entity = &player.get_entity();
                    let world = entity.world.load_full();
                    if let Some(server_arc) = world.server.upgrade() {
                        let mut abort_event = crate::plugin::api::events::block::block_damage_abort::BlockDamageAbortEvent::new(
                            player.clone(),
                            player_action.position,
                            world.clone(),
                            player.inventory().held_item(),
                        );
                        server_arc
                            .plugin_manager
                            .fire_blocking(&server_arc, &mut abort_event);
                    }

                    player.mining.store(false, Ordering::Relaxed);
                    world.set_block_breaking(
                        entity,
                        player_action.position,
                        BlockBreakingProgress::Stop,
                    );
                    self.update_sequence(player_action.sequence.0);
                }
                Status::FinishedDigging => {
                    let location = player_action.position;
                    if !player.can_interact_with_block_at(&location, 1.0) {
                        warn!(
                            "Player {0} tried to interact with block out of reach at {1}",
                            player.gameprofile.name, player_action.position
                        );
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }

                    let entity = &player.get_entity();
                    let world = entity.world.load_full();
                    let gamemode = player.gamemode.load();
                    // Vanilla STOP_DESTROY_BLOCK only applies to the current destroy target.
                    let is_mining_target = player.mining.load(Ordering::Relaxed)
                        && *player
                            .mining_pos
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            == location;
                    if !is_mining_target {
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }

                    let Some(state) = world.get_block_state_if_loaded(&location) else {
                        self.update_sequence(player_action.sequence.0);
                        return;
                    };
                    let block = Block::from_state_id(state.id);
                    // Vanilla `getDestroyProgress`, which returns 0 for unbreakable blocks.
                    let speed = block::calc_block_breaking(player, state, block);
                    if state.is_air()
                        || speed <= 0.0
                        || player.cannot_mine_block(Some(server), block, gamemode)
                    {
                        player.stop_mining();
                        self.sync_block_state_to_client(&world, location);
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }

                    if gamemode == GameMode::Creative {
                        player.stop_mining();
                        player.commit_block_break(&world, &location, state, gamemode);
                        self.sync_block_state_to_client(&world, location);
                        self.update_sequence(player_action.sequence.0);
                        return;
                    }

                    let progress = speed
                        * (player.tick_counter.load(Ordering::Relaxed)
                            - player.start_mining_time.load(Ordering::Relaxed)
                            + 1) as f32;
                    if progress >= FINISHED_DIGGING_PROGRESS_THRESHOLD {
                        player.stop_mining();
                        player.commit_block_break(&world, &location, state, gamemode);
                        self.sync_block_state_to_client(&world, location);
                    } else {
                        // Vanilla `hasDelayedDestroy`: a finish can arrive before the server
                        // tick has caught up, so keep mining until progress reaches 1.0.
                        player.start_delayed_destroy(location);
                    }

                    self.update_sequence(player_action.sequence.0);
                }
                Status::DropItem => {
                    player.drop_held_item(false);
                }
                Status::DropItemStack => {
                    player.drop_held_item(true);
                }
                Status::ReleaseItemInUse => {
                    let item_in_use = player
                        .living_entity
                        .item_in_use
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if let Some(stack) = item_in_use {
                        server.item_registry.on_stopped_using(&stack, player);
                    }

                    player.living_entity.clear_active_hand();
                }
                Status::SwapItem => {
                    player.swap_item();
                }
                Status::SpearJab => {
                    if player.gamemode.load() == GameMode::Spectator {
                        return;
                    }

                    let stack = player.inventory().held_item();
                    server.item_registry.on_spear_jab(&stack, player);
                }
                // The block being mined does not change, so there is nothing to update
                Status::ChangeDestroyDirection => {}
            },
            Err(_) => self.try_kick(&TextComponent::text("Invalid status")),
        }
    }

    pub fn update_sequence(&self, sequence: i32) {
        if sequence < 0 {
            error!("Expected packet sequence >= 0");
        }
        self.packet_sequence.store(
            self.packet_sequence.load(Ordering::Relaxed).max(sequence),
            Ordering::Relaxed,
        );
    }

    fn reject_block_damage(
        &self,
        player: &Player,
        world: &Arc<World>,
        position: BlockPos,
        sequence: i32,
    ) {
        if Arc::ptr_eq(world, &player.world()) {
            Self::retire_delayed_destroy_at(player, position);
            player.stop_mining();
            if Arc::ptr_eq(world, &player.world())
                && let Some(state) = world.get_block_state_if_loaded(&position)
            {
                self.try_send_packet(&CBlockUpdate::new(
                    position,
                    VarInt(i32::from(state.id.as_u16())),
                ));
            }
        }
        self.update_sequence(sequence);
    }

    fn retire_delayed_destroy_at(player: &Player, position: BlockPos) {
        if player.has_delayed_destroy.load(Ordering::Relaxed) {
            let delayed_position = player
                .delayed_destroy_pos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *delayed_position == position {
                player.has_delayed_destroy.store(false, Ordering::Relaxed);
            }
        }
    }

    fn sync_block_state_to_client(&self, world: &World, position: BlockPos) {
        let synced_state_id = world.get_block_state_id(&position);
        self.try_send_packet(&CBlockUpdate::new(
            position,
            VarInt(i32::from(synced_state_id.as_u16())),
        ));
    }
}
