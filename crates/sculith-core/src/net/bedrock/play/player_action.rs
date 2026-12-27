#[allow(clippy::wildcard_imports)]
use super::*;
use crate::entity::decoration::item_frame::ItemFrameEntity;
use crate::net::bedrock::mining::MIN_PREDICTED_BREAK_PROGRESS;
use crate::plugin::api::events::block::block_damage::BlockDamageEvent;
use crate::world::World;
use sculith_data::{BlockState, BlockStateId};

impl BedrockClient {
    pub(crate) fn expect_dimension_ack(&self) {
        if self.is_current_protocol() {
            self.activity
                .dimension_ack_pending
                .store(true, Ordering::Release);
        }
    }

    pub fn handle_player_action(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        packet: &SPlayerAction,
    ) {
        let mut spin_attack_prediction = None;
        self.apply_player_action(
            player,
            server,
            packet.action,
            packet.block_position,
            &mut spin_attack_prediction,
        );
        self.reconcile_spin_attack_prediction(player, spin_attack_prediction);
    }

    #[expect(clippy::match_same_arms)]
    #[expect(clippy::too_many_lines)]
    pub(in crate::net::bedrock) fn apply_player_action(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        action: PlayerAction,
        location: BlockPos,
        spin_attack_prediction: &mut Option<bool>,
    ) {
        if !player.has_client_loaded()
            || ((player.living_entity.dead.load(Ordering::Relaxed)
                || player.living_entity.health.load() <= 0.0)
                && !matches!(action, PlayerAction::Respawn))
        {
            return;
        }
        player.update_last_action_time();

        match action {
            PlayerAction::StartDestroyBlock
            | PlayerAction::CreativeDestroyBlock
            | PlayerAction::ContinueDestroyBlock => {
                if !player.can_interact_with_block_at(&location, 1.0) {
                    return;
                }

                let entity = &player.get_entity();
                let world = entity.world.load_full();
                let (block, state) = world.get_block_and_state(&location);

                if player.mining.load(Ordering::Relaxed)
                    && *player
                        .mining_pos
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        != location
                {
                    player.stop_mining();
                }

                if state.is_air() {
                    // A held punch must not remove the emptied frame a second time.
                    let projected = if matches!(action, PlayerAction::ContinueDestroyBlock) {
                        ItemFrameEntity::at_block(&world, location).is_some()
                    } else {
                        ItemFrameEntity::handle_bedrock_action(self, player, server, location, None)
                    };
                    if projected {
                        player.stop_mining();
                        return;
                    }
                }
                let gamemode = player.gamemode.load();
                if player.cannot_mine_block(Some(server), block, gamemode) {
                    player.stop_mining();
                    self.sync_mining_block(&world, location, state.id);
                    return;
                }

                let starts_breaking = !state.is_air()
                    && (gamemode == GameMode::Creative
                        || !player.mining.load(Ordering::Relaxed)
                        || *player
                            .mining_pos
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            != location);
                let insta_break = if starts_breaking
                    && server.plugin_manager.has_handlers::<BlockDamageEvent>()
                {
                    // Continuing a hold cannot start a new session after a veto.
                    let decision = if matches!(action, PlayerAction::ContinueDestroyBlock) {
                        None
                    } else {
                        player
                            .block_damage_insta_break(server, &world, location, state, gamemode)
                            .filter(|_| !player.cannot_mine_block(Some(server), block, gamemode))
                    };
                    let Some(insta_break) = decision else {
                        if !player.mining.load(Ordering::Relaxed) {
                            self.sync_current_mining_block(player, &world, location);
                        }
                        return;
                    };
                    insta_break
                } else {
                    false
                };

                if gamemode == GameMode::Creative {
                    player.stop_mining();
                    if !player.commit_block_break(&world, &location, state, gamemode) {
                        self.sync_mining_block(
                            &world,
                            location,
                            world.get_block_state_id(&location),
                        );
                    }
                } else if !state.is_air() {
                    if starts_breaking {
                        server
                            .block_registry
                            .attack(&world, block, state, &location, player);
                    }
                    let speed = crate::block::calc_block_breaking(player, state, block);
                    let forced = insta_break && speed > 0.0;
                    if forced && !player.is_valid_mining_start(&world, location, state.id, gamemode)
                    {
                        self.sync_current_mining_block(player, &world, location);
                        return;
                    }
                    if forced || speed >= 1.0 {
                        player.stop_mining();
                        let broken_state = if forced {
                            state
                        } else {
                            world.get_block_state(&location)
                        };
                        if !player.commit_block_break(&world, &location, broken_state, gamemode) {
                            self.sync_current_mining_block(player, &world, location);
                        }
                    } else {
                        let mut mining_pos = player
                            .mining_pos
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let progress = if starts_breaking {
                            self.begin_world_mining(player, &world, location, state.id);
                            player.mining.store(true, Ordering::Relaxed);
                            *mining_pos = location;
                            (speed * 10.0) as i32
                        } else {
                            player.current_block_destroy_stage.load(Ordering::Relaxed)
                        };
                        drop(mining_pos);
                        let old_speed = player
                            .current_block_breaking_speed
                            .swap(speed.to_bits(), Ordering::Relaxed);
                        if starts_breaking {
                            world.set_block_breaking(
                                entity,
                                location,
                                BlockBreakingProgress::Start {
                                    stage: progress,
                                    speed,
                                },
                            );
                            player
                                .current_block_destroy_stage
                                .store(progress, Ordering::Relaxed);
                        } else if old_speed != speed.to_bits() {
                            world.set_block_breaking(
                                entity,
                                location,
                                BlockBreakingProgress::Update {
                                    stage: progress,
                                    speed: Some(speed),
                                },
                            );
                        }
                    }
                }
            }
            action @ (PlayerAction::PredictDestroyBlock | PlayerAction::StopDestroyBlock) => {
                if !player.can_interact_with_block_at(&location, 1.0) {
                    return;
                }

                let entity = &player.get_entity();
                let world = entity.world.load_full();

                let (block, state) = world.get_block_and_state(&location);
                let gamemode = player.gamemode.load();
                if gamemode != GameMode::Creative && !state.is_air() {
                    if player.cannot_mine_block(Some(server), block, gamemode) {
                        player.stop_mining();
                        self.sync_mining_block(&world, location, state.id);
                        return;
                    }
                    let speed = crate::block::calc_block_breaking(player, state, block);
                    let baseline =
                        player.mining_ticks_since(player.start_mining_time.load(Ordering::Relaxed));
                    let active = player.mining.load(Ordering::Relaxed)
                        && *player
                            .mining_pos
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            == location;
                    let elapsed = if active {
                        let Some(elapsed) = self.mining_prediction_ticks(
                            server, player, &world, location, state.id, baseline,
                        ) else {
                            self.sync_mining_block(&world, location, state.id);
                            player.stop_mining();
                            return;
                        };
                        elapsed
                    } else {
                        0
                    };
                    if active && speed * elapsed as f32 >= MIN_PREDICTED_BREAK_PROGRESS {
                        player.stop_mining();
                        if (elapsed > baseline
                            && !player.is_current_mining_target(&world, location, state.id))
                            || !player.commit_block_break(&world, &location, state, gamemode)
                        {
                            self.sync_mining_block(
                                &world,
                                location,
                                world.get_block_state_id(&location),
                            );
                        }
                    } else {
                        self.sync_mining_block(&world, location, state.id);
                        if matches!(action, PlayerAction::StopDestroyBlock) {
                            player.stop_mining();
                        } else {
                            world.set_block_breaking(
                                entity,
                                location,
                                BlockBreakingProgress::Update {
                                    stage: player
                                        .current_block_destroy_stage
                                        .load(Ordering::Relaxed),
                                    speed: Some(speed),
                                },
                            );
                        }
                    }
                } else if matches!(action, PlayerAction::StopDestroyBlock) {
                    player.stop_mining();
                }
            }
            PlayerAction::CrackBlock => {
                // Don't do anything for this action. It is no longer used. Block
                // cracking is done fully server-side.
            }
            PlayerAction::AbortDestroyBlock => {
                player.stop_mining();
            }
            PlayerAction::DropItem => {
                player.drop_held_item(false);
            }
            PlayerAction::StartGliding | PlayerAction::StopGliding => {
                player.apply_bedrock_glide_input(
                    server,
                    matches!(action, PlayerAction::StartGliding),
                );
            }
            PlayerAction::StartSwimming | PlayerAction::StopSwimming => {
                player.apply_bedrock_swim_input(matches!(action, PlayerAction::StartSwimming));
            }
            PlayerAction::StartSpinAttack | PlayerAction::StopSpinAttack => {
                *spin_attack_prediction = Some(matches!(action, PlayerAction::StartSpinAttack));
            }
            PlayerAction::StartSprinting => {
                player.apply_sprint_input(server, true);
            }
            PlayerAction::StopSprinting => {
                player.apply_sprint_input(server, false);
            }
            PlayerAction::StartCrawling | PlayerAction::StopCrawling => {
                player.apply_bedrock_crawl_input(matches!(action, PlayerAction::StartCrawling));
            }
            PlayerAction::StopSleeping => {
                player.wake_up();
            }
            PlayerAction::Respawn
                if player.living_entity.is_dead_or_dying()
                    && !crate::net::bedrock::rejoin_respawn::defer_action(self, player) =>
            {
                player.request_client_respawn();
            }
            // TODO
            _ => {}
        }
    }

    fn sync_mining_block(&self, world: &World, position: BlockPos, state: BlockStateId) {
        use sculith_protocol::bedrock::client::CBlockActorData;
        use sculith_world::chunk::palette::bedrock_water_state;

        // A predicted break can remove the block actor and secondary water layer
        // on this client. Neither is encoded in the primary runtime ID.
        // PacketSentEvent can replace the actor while the primary update is sent.
        // Keep only the public tags, never a world guard, across the callback.
        let actor = if state.to_state().block_entity_type == u16::MAX {
            None
        } else {
            world.bedrock_block_entity_data(state, position)
        };
        let water = bedrock_water_state(state);
        self.try_enqueue_client_packet(&CUpdateBlock::new(
            position,
            BlockState::to_be_network_id(state),
        ));
        if let Some(data) = actor {
            self.try_enqueue_client_packet(&CBlockActorData::new(position, data));
        }
        if water != BlockStateId::AIR {
            self.try_enqueue_client_packet(&CUpdateBlock::with_layer(
                position,
                BlockState::to_be_network_id(water),
                1,
            ));
        }
    }

    fn sync_current_mining_block(&self, player: &Player, world: &World, position: BlockPos) {
        if std::ptr::eq(player.get_entity().world.load().as_ref(), world)
            && let Some(state) = world.get_block_state_if_loaded(&position)
        {
            self.sync_mining_block(world, position, state.id);
        }
    }
}
