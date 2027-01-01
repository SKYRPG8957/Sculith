use std::sync::{
    Arc, Weak,
    atomic::Ordering::{AcqRel, Acquire, Relaxed},
};

use sculith_inventory::screen_handler::ScreenHandler;
use sculith_protocol::{
    RawPacket,
    bedrock::{
        network_stack_latency::NetworkStackLatency,
        server::{
            client_cache_blob_status::SClientCacheBlobStatus,
            inventory_transaction::{HandSlot, SInventoryTransaction, TransactionData},
            item_stack_request::{ItemStackRequest, SItemStackRequest},
            player_auth_input::SPlayerAuthInput,
        },
    },
    codec::{var_int::VarInt, var_ulong::VarULong},
    packet::Packet,
    serial::PacketRead,
};
use sculith_util::math::{position::BlockPos, vector2::Vector2};

use crate::{
    entity::{
        EntityBase,
        player::{
            Player,
            client_move::{
                CommittedPlayerMove, RegionalClientMove, RegionalMoveContext, RegionalMoveStamp,
            },
        },
    },
    plugin::server::packet::{PacketReceivedEvent, PacketSentEvent},
    server::{Server, TickDeadline, player_commands::PlayerCommandIngress},
    world::{RegionChunks, World},
};

use super::{
    BedrockClient, SClientCacheStatus, SLoadingScreen, SPacketViolationWarning,
    SRequestChunkRadius, SResourcePackChunkRequest, SResourcePackClientResponse, SRespawn,
    SSetLocalPlayerAsInitialized, play::item_stack_request::WaitingStorageBatch,
};

const REGIONAL_PACKET_BUDGET: usize = 8;
const REGIONAL_MOVEMENT_BYTES: usize = 512;
const REGIONAL_ATTACK_BYTES: usize = 512;

pub(super) struct ReceivedPlayInput {
    packet: RawPacket,
    epoch: u64,
    arrival_motion: bool,
}

// The raw packet remains available for translation, hook edits and changes of owner.
pub(super) struct QueuedPlayInput {
    // An idle check can put the untouched packet back. The region must
    // still get its first attempt, including for inventory and mining.
    inspected_only: bool,
    packet: RawPacket,
    epoch: u64,
    arrival_motion: bool,
    movement: Option<PreparedMovement>,
    attack: Option<PreparedAttack>,
    waiting_storage: Option<Box<WaitingStorageBatch>>,
}

impl From<ReceivedPlayInput> for QueuedPlayInput {
    fn from(received: ReceivedPlayInput) -> Self {
        Self {
            inspected_only: false,
            packet: received.packet,
            epoch: received.epoch,
            arrival_motion: received.arrival_motion,
            movement: None,
            attack: None,
            waiting_storage: None,
        }
    }
}

impl QueuedPlayInput {
    const fn waiting_storage(epoch: u64, batch: Box<WaitingStorageBatch>) -> Self {
        Self {
            inspected_only: false,
            // The decoded batch replaces the raw bytes so filtering and authorization run once.
            packet: RawPacket {
                id: SItemStackRequest::PACKET_ID,
                payload: bytes::Bytes::new(),
            },
            epoch,
            arrival_motion: false,
            movement: None,
            attack: None,
            waiting_storage: Some(batch),
        }
    }
}

struct PreparedAttack {
    extent: Weak<[Vector2<i32>]>,
    target: Weak<dyn EntityBase>,
    packet: SInventoryTransaction,
}

impl PreparedAttack {
    fn is_current(&self, player: &Player) -> bool {
        let Some(extent) = owned_extent(&self.extent, player) else {
            return false;
        };
        self.target.upgrade().is_some_and(|target| {
            prepared_attack_target_is_current(&player.world(), &extent, &target)
        })
    }
}

struct PreparedMovement {
    extent: Weak<[Vector2<i32>]>,
    input: SPlayerAuthInput,
    fully_read: bool,
    continuation: Option<RegionalInputContinuation>,
}

enum RegionalInputContinuation {
    FinishMovement(CommittedPlayerMove),
    ApplyActions(RegionalMoveStamp),
}

enum RegionalMovePreparation {
    Consumed,
    Deferred,
    DeferredAction,
    Unprepared,
}

fn owned_extent(owner: &Weak<[Vector2<i32>]>, player: &Player) -> Option<RegionChunks> {
    let extent = owner.upgrade()?;
    let world = player.world();
    let layout = world.region_layout.load();
    (player.can_simulate_in(&world)
        && layout
            .owner(player.get_entity().chunk_pos.load())
            .and_then(|owner| layout.chunks(owner))
            .is_some_and(|current| Arc::ptr_eq(current, &extent)))
    .then_some(extent)
}

fn prepared_attack_target_is_current(
    world: &World,
    extent: &RegionChunks,
    target: &Arc<dyn EntityBase>,
) -> bool {
    let base = target.get_entity();
    let layout = world.region_layout.load();
    !base.is_removed()
        && std::ptr::eq(base.world.load().as_ref(), world)
        && layout
            .owner(base.chunk_pos.load())
            .and_then(|owner| layout.chunks(owner))
            .is_some_and(|current| Arc::ptr_eq(current, extent))
        && world
            .get_entity_by_id(base.entity_id)
            .is_some_and(|registered| Arc::ptr_eq(&registered, target))
}

impl BedrockClient {
    pub(crate) fn regional_work(&self) -> &std::sync::Mutex<()> {
        &self.activity.regional_work
    }

    pub(crate) fn inventory_edits(&self) -> &crate::server::PlayerInventoryEdits {
        &self.activity.inventory_edits
    }

    pub(crate) fn with_idle_play_ingress<R>(&self, apply: impl FnOnce() -> R) -> Option<R> {
        let head = self.activity.inbound_head.try_lock().ok()?;
        (head.is_none() && self.activity.inbound_queue.is_empty()).then(apply)
    }

    pub(crate) fn with_idle_player_inventory<R>(
        &self,
        player: &Player,
        apply: impl FnOnce(&mut dyn ScreenHandler) -> R,
    ) -> Option<R> {
        let head = self.activity.inbound_head.try_lock().ok()?;
        let screen = player.current_screen_handler.try_lock().ok()?;
        if head.is_some()
            || !self.activity.inbound_queue.is_empty()
            || !player.has_client_loaded()
            || self.inventory_opened.load(Relaxed)
            || !std::ptr::addr_eq(
                Arc::as_ptr(&screen),
                Arc::as_ptr(&player.player_screen_handler),
            )
        {
            return None;
        }
        let mut handler = screen.try_lock().ok()?;
        Some(apply(&mut *handler))
    }

    pub(super) fn enqueue_play_input(&self, player: &Arc<Player>, packet: RawPacket) {
        // Read the epoch before the phase. A concurrent cutover will either
        // discard the old epoch or make the Arriving phase visible here.
        let epoch = self.world_input_epoch();
        // World ownership can finish moving before the destination terrain is queued.
        let arriving =
            player.is_arriving_in_world() || self.activity.dimension_ack_pending.load(Acquire);
        let arrival_motion = arriving && packet.id == SPlayerAuthInput::PACKET_ID;
        if arriving && !arrival_motion && !Self::accepts_arrival_packet(packet.id) {
            return;
        }
        let movement = Self::can_prepare_movement(&packet);
        let ready = (Self::is_regional_reply(packet.id)
            || movement
            || Self::can_prepare_attack(&packet)
            || Self::can_route_inventory(&packet)
            || Self::can_route_inventory_screen(&packet)
            || Self::can_route_hotbar(&packet)
            || Self::can_route_block_use(&packet)
            || Self::can_route_mining_action(&packet))
            && self.is_current_protocol();
        self.activity.inbound_queue.push(ReceivedPlayInput {
            packet,
            epoch,
            arrival_motion,
        });
        if ready {
            let world = player.world();
            world.offer_regional_input(self.id, player);
            if movement && !arrival_motion {
                world.movement_wake.request();
            }
        }
    }

    pub(crate) fn begin_world_input_epoch(&self) {
        self.activity.inbound_epoch.fetch_add(1, AcqRel);
    }

    pub(crate) fn world_input_epoch(&self) -> u64 {
        self.activity.inbound_epoch.load(Acquire)
    }

    const fn is_connection_packet(id: i32) -> bool {
        Self::is_regional_reply(id)
            || matches!(
                id,
                SClientCacheStatus::PACKET_ID
                    | SRequestChunkRadius::PACKET_ID
                    | SResourcePackClientResponse::PACKET_ID
                    | SResourcePackChunkRequest::PACKET_ID
                    | SPacketViolationWarning::PACKET_ID
            )
    }

    const fn accepts_arrival_packet(id: i32) -> bool {
        Self::is_connection_packet(id)
            || matches!(
                id,
                SSetLocalPlayerAsInitialized::PACKET_ID
                    | SRespawn::PACKET_ID
                    | SLoadingScreen::PACKET_ID
            )
    }

    fn input_is_current(&self, id: i32, epoch: u64) -> bool {
        Self::is_connection_packet(id) || epoch == self.world_input_epoch()
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Packet owners share the connection's input order"
    )]
    pub(crate) fn drain_world_input(
        self: &Arc<Self>,
        player: &Player,
        commands: Option<PlayerCommandIngress<'_>>,
        world_owner: Option<&Arc<World>>,
        budget: usize,
    ) {
        // Keep the region and world from consuming the same connection concurrently.
        let Ok(mut head) = self.activity.inbound_head.try_lock() else {
            return;
        };
        // Charge both the probe reply and the step to this world's input budget.
        let early = usize::from(self.activity.walk_between_ticks.swap(false, Relaxed))
            + usize::from(self.activity.probe_between_ticks.swap(false, Relaxed));
        let budget = budget.saturating_sub(early);
        if head.is_none() && self.activity.inbound_queue.is_empty() {
            return;
        }
        let world = player.world();
        let owned = world_owner.is_some_and(|owner| Arc::ptr_eq(owner, &world));
        let Some(player) = world
            .get_player_by_uuid(player.gameprofile.id)
            .filter(|registered| std::ptr::eq(registered.as_ref(), player))
        else {
            return;
        };
        let Some(server) = world.server.upgrade() else {
            return;
        };
        let mut spin_attack_prediction = None;
        for _ in 0..budget {
            let Some(QueuedPlayInput {
                inspected_only: _,
                packet,
                epoch,
                arrival_motion,
                mut movement,
                attack,
                waiting_storage,
            }) = head
                .take()
                .or_else(|| self.activity.inbound_queue.pop().map(Into::into))
            else {
                break;
            };
            if self.is_closed() {
                break;
            }
            if !self.input_is_current(packet.id, epoch) {
                continue;
            }
            if let Some(waiting) = waiting_storage {
                if epoch == self.world_input_epoch()
                    && let Some(waiting) = self.resume_queued_stack_requests(&player, waiting)
                {
                    *head = Some(QueuedPlayInput::waiting_storage(epoch, waiting));
                    break;
                }
                continue;
            }
            if movement.as_mut().is_some_and(|movement| {
                self.finish_regional_move_input(
                    &player,
                    &server,
                    movement,
                    &mut spin_attack_prediction,
                )
            }) {
                continue;
            }
            let original = (movement.is_some() || attack.is_some()).then(|| packet.payload.clone());
            let Some(packet) = self.filter_play_packet(&server, &player, packet) else {
                continue;
            };
            if arrival_motion {
                // Input received while loading may confirm the committed position,
                // but must not move, mine, or edit inventory after loading finishes.
                self.confirm_arrival_motion(&player, &packet);
                continue;
            }
            let unchanged = original.is_some_and(|raw| {
                std::ptr::eq(packet.payload.as_ref(), raw.as_ref()) && self.is_current_protocol()
            });
            if let Some(movement) = movement
                && unchanged
                && packet.id == SPlayerAuthInput::PACKET_ID
                && let Some(extent) = owned_extent(&movement.extent, &player)
            {
                tracing::trace!(
                    player = %player.gameprofile.name,
                    input_tick = movement.input.tick.0,
                    "Applying region-prepared Bedrock movement"
                );
                self.apply_player_auth_input(
                    &player,
                    movement.input,
                    &server,
                    &mut spin_attack_prediction,
                    owned.then_some(&extent),
                );
            } else if let Some(attack) = attack
                && unchanged
                && packet.id == SInventoryTransaction::PACKET_ID
                && owned
                && attack.is_current(&player)
            {
                tracing::trace!(player = %player.gameprofile.name, "Applying region-prepared Bedrock melee attack");
                self.handle_inventory_action(&player, attack.packet);
            } else if packet.id == SItemStackRequest::PACKET_ID {
                if epoch != self.world_input_epoch() {
                    continue;
                }
                match self.read_input(|| SItemStackRequest::read(&mut packet.payload.as_ref())) {
                    Ok(request) => {
                        if let Some(waiting) = self.start_queued_stack_requests(&player, request) {
                            *head = Some(QueuedPlayInput::waiting_storage(epoch, waiting));
                            break;
                        }
                    }
                    Err(err) => tracing::error!("Failed to handle Bedrock play packet: {err}"),
                }
            } else if let Err(err) = self.handle_queued_play_packet(
                &player,
                &server,
                &packet,
                &mut spin_attack_prediction,
                commands,
            ) {
                tracing::error!("Failed to handle Bedrock play packet: {err}");
            }
        }
        // A trident release can follow its predicted start in the same packet drain.
        self.reconcile_spin_attack_prediction(&player, spin_attack_prediction);
        let waiting_storage = head
            .as_ref()
            .is_some_and(|input| input.waiting_storage.is_some());
        drop(head);
        // A world-only packet can have held the head while regional work was offered.
        if owned && !waiting_storage && !self.activity.inbound_queue.is_empty() {
            player.world().offer_regional_input(self.id, &player);
        }
    }

    fn confirm_arrival_motion(&self, player: &Arc<Player>, packet: &RawPacket) {
        if packet.id == SPlayerAuthInput::PACKET_ID
            && let Ok(input) =
                self.read_input(|| SPlayerAuthInput::read(&mut packet.payload.as_ref()))
        {
            self.await_teleport(player, &input);
        }
    }

    fn finish_regional_move_input(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        prepared: &mut PreparedMovement,
        spin_attack_prediction: &mut Option<bool>,
    ) -> bool {
        let Some(continuation) = prepared.continuation.take() else {
            return false;
        };
        let (stamp, movement_finished) = match continuation {
            RegionalInputContinuation::FinishMovement(committed) => (
                committed.stamp,
                player.finish_regional_client_move_for(&committed),
            ),
            RegionalInputContinuation::ApplyActions(stamp) => (stamp, true),
        };
        let mining = Self::inline_mining_action(&prepared.input);
        // A corrected or superseded pose cannot authorize its remaining input.
        let current = || movement_finished && stamp.is_current(player, &player.world());
        if let Some(interaction) = prepared.input.item_interaction.take() {
            self.finish_inline_block_use(player, interaction, stamp, movement_finished);
        }
        if let Some(request) = prepared.input.item_stack_request.take() {
            self.finish_inline_inventory(player, request, current());
        }
        if let Some((action, position)) = mining
            && current()
        {
            self.apply_player_action(player, server, action, position, spin_attack_prediction);
        }
        true
    }

    const fn is_regional_reply(id: i32) -> bool {
        matches!(
            id,
            NetworkStackLatency::PACKET_ID | SClientCacheBlobStatus::PACKET_ID
        )
    }

    fn handle_regional_reply(&self, player: &Player, packet: &RawPacket) {
        let reader = &mut packet.payload.as_ref();
        let result = if packet.id == NetworkStackLatency::PACKET_ID {
            self.read_input(|| NetworkStackLatency::read(reader))
                .map(|packet| self.apply_network_stack_latency(player, packet, false))
        } else {
            self.read_input(|| SClientCacheBlobStatus::read(reader))
                .map(|packet| self.apply_client_cache_blob_status(packet, false))
        };
        if let Err(error) = result {
            tracing::error!(
                packet_id = packet.id,
                "Failed to handle Bedrock play packet: {error}"
            );
        }
    }

    const fn can_prepare_movement(packet: &RawPacket) -> bool {
        packet.id == SPlayerAuthInput::PACKET_ID && packet.payload.len() <= REGIONAL_MOVEMENT_BYTES
    }

    fn can_prepare_attack(packet: &RawPacket) -> bool {
        // The simple entity-use transaction has no old request, legacy slots or actions.
        if packet.id != SInventoryTransaction::PACKET_ID
            || packet.payload.len() > REGIONAL_ATTACK_BYTES
        {
            return false;
        }
        let Some(mut data) = packet.payload.strip_prefix(&[0, 0, 3, 0]) else {
            return false;
        };
        VarULong::read(&mut data).is_ok()
            && VarInt::read(&mut data).is_ok_and(|action| action.0 == 1)
    }

    fn prepare_attack(
        &self,
        player: &Player,
        mut payload: &[u8],
        extent: &RegionChunks,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> Option<PreparedAttack> {
        let packet = self
            .read_input(|| SInventoryTransaction::read(&mut payload))
            .ok()?;
        let TransactionData::UseItemOnEntity(data) = &packet.transaction_data else {
            return None;
        };
        if !payload.is_empty() || data.action_type.0 != 1 || data.hand != HandSlot::Mainhand {
            return None;
        }
        let world = player.world();
        let target =
            world.get_entity_by_id(i32::try_from(data.target_entity_runtime_id.0).ok()?)?;
        let base = target.get_entity();
        (!base.is_removed()
            && std::ptr::eq(base.world.load().as_ref(), world.as_ref())
            && owns(base.chunk_pos.load())
            && owns(player.get_entity().chunk_pos.load()))
        .then(|| PreparedAttack {
            extent: Arc::downgrade(extent),
            target: Arc::downgrade(&target),
            packet,
        })
    }

    pub(crate) fn has_waiting_input(&self) -> bool {
        !self.activity.inbound_queue.is_empty()
            || self
                .activity
                .inbound_head
                .try_lock()
                .is_ok_and(|head| head.is_some())
    }

    fn waiting_packet<'a>(
        &self,
        head: &'a mut Option<QueuedPlayInput>,
    ) -> Option<&'a QueuedPlayInput> {
        // The region may already have decoded this packet without applying
        // it. A continuation, however, has committed effects and must remain
        // with its original consumer.
        if let Some(queued) = head {
            if queued.inspected_only
                || queued
                    .movement
                    .as_ref()
                    .is_some_and(|m| m.continuation.is_some())
            {
                return None;
            }
            Some(queued)
        } else {
            let queued = head.insert(self.activity.inbound_queue.pop()?.into());
            queued.inspected_only = true;
            Some(queued)
        }
    }

    pub(crate) fn try_waiting_step(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        extent: &RegionChunks,
        chunk: Vector2<i32>,
    ) {
        use sculith_protocol::bedrock::server::player_auth_input::InputData;

        const WALK: u128 = (1 << InputData::VerticalCollision as usize)
            | (1 << InputData::Up as usize)
            | (1 << InputData::Down as usize)
            | (1 << InputData::Left as usize)
            | (1 << InputData::Right as usize)
            | (1 << InputData::UpLeft as usize)
            | (1 << InputData::UpRight as usize)
            | (1 << InputData::DownLeft as usize)
            | (1 << InputData::DownRight as usize);
        let Ok(position) = self.regional_work().try_lock() else {
            return;
        };
        let Ok(mut head) = self.activity.inbound_head.try_lock() else {
            return;
        };
        if self.activity.walk_between_ticks.load(Relaxed)
            || self.is_closed()
            || !self.is_current_protocol()
            || server.plugin_manager.has_handlers::<PacketReceivedEvent>()
            || server.plugin_manager.has_handlers::<PacketSentEvent>()
        {
            return;
        }
        let Some(mut queued) = self.waiting_packet(&mut head) else {
            return;
        };
        // The server's periodic ping often returns just ahead of a walk.
        // Service at most one reply in order. Never skip gameplay packets.
        if queued.packet.id == NetworkStackLatency::PACKET_ID
            && queued.epoch == self.world_input_epoch()
            && !self.activity.probe_between_ticks.load(Relaxed)
        {
            self.handle_regional_reply(player, &queued.packet);
            self.activity.probe_between_ticks.store(true, Relaxed);
            *head = None;
            let Some(next) = self.waiting_packet(&mut head) else {
                return;
            };
            queued = next;
        }
        if queued.arrival_motion
            || queued.epoch != self.world_input_epoch()
            || !Self::can_prepare_movement(&queued.packet)
        {
            return;
        }
        let Some(step) = self.prepare_movement(player, &queued.packet.payload, extent, &|pos| {
            pos == chunk || player.world().level.is_chunk_loaded(&pos)
        }) else {
            return;
        };
        let flags = &step.input.input_data;
        let base = player.get_entity();
        let motion = player.feet_from_bedrock_pos(step.input.position.to_f64()) - base.pos.load();
        if !step.fully_read
            || !player.has_client_loaded()
            || base.has_vehicle()
            || motion.y.abs() > 0.000_02
            || motion.horizontal_length_squared() > 1.0
            || flags.bits & !WALK != 0
            || !flags.get(InputData::VerticalCollision as usize)
            || step.input.item_stack_request.is_some()
            || step.input.item_interaction.is_some()
            || step.input.block_actions.is_some()
        {
            return;
        }
        // We hold both the world and all its regions. Use the ordinary world
        // handler even when viewers overlap or a level step reports zero Y
        // velocity. VerticalCollision alone never establishes ground contact.
        // The scheduler owns the world and its regions, and head keeps this
        // input exclusive. A fallback crossing takes regional_work itself in
        // move_player_across_chunks, so release the admission guard first.
        drop(position);
        self.apply_player_auth_input(player, step.input, server, &mut None, Some(extent));
        self.activity.walk_between_ticks.store(true, Relaxed);
        *head = None;
    }

    fn prepare_movement(
        &self,
        player: &Player,
        mut payload: &[u8],
        extent: &RegionChunks,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> Option<PreparedMovement> {
        let input = self
            .read_input(|| SPlayerAuthInput::read(&mut payload))
            .ok()?;
        let position = input.position;
        if ![position.x, position.y, position.z]
            .into_iter()
            .all(f32::is_finite)
            || !owns(BlockPos::floored_v(position.to_f64()).chunk_position())
            || !owns(player.get_entity().chunk_pos.load())
        {
            return None;
        }
        Some(PreparedMovement {
            extent: Arc::downgrade(extent),
            input,
            fully_read: payload.is_empty(),
            continuation: None,
        })
    }

    fn route_move(
        &self,
        player: &Arc<Player>,
        region: &mut RegionalMoveContext<'_>,
        deadline: TickDeadline,
        queued: &mut QueuedPlayInput,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> RegionalMovePreparation {
        let server = region.server;
        if !player.get_entity().on_ground.load(Relaxed) && !player.is_flying() {
            return RegionalMovePreparation::Unprepared;
        }
        let Some(mut prepared) =
            self.prepare_movement(player, &queued.packet.payload, region.extent, owns)
        else {
            return RegionalMovePreparation::Unprepared;
        };
        if prepared.fully_read {
            match self.try_accept_regional_auth_move(player, region, &prepared.input) {
                Some(RegionalClientMove::Complete {
                    position_changed,
                    rotation_changed,
                    stamp,
                }) => {
                    if let Some(action) = self.deferred_inline_action(
                        player,
                        server,
                        &prepared.input,
                        deadline,
                        (stamp, position_changed),
                        owns,
                    ) {
                        tracing::trace!(player = %player.gameprofile.name, input_tick = prepared.input.tick.0, "Deferred {action} after regional movement");
                        prepared.continuation =
                            Some(RegionalInputContinuation::ApplyActions(stamp));
                        queued.movement = Some(prepared);
                        return RegionalMovePreparation::DeferredAction;
                    }
                    let message = if position_changed {
                        "Completed grounded Bedrock movement on its region"
                    } else {
                        "Consumed stationary Bedrock input on its region"
                    };
                    tracing::trace!(
                        player = %player.gameprofile.name,
                        rotation_changed,
                        input_tick = prepared.input.tick.0,
                        "{message}"
                    );
                    return RegionalMovePreparation::Consumed;
                }
                Some(RegionalClientMove::Committed(committed)) => {
                    prepared.continuation =
                        Some(RegionalInputContinuation::FinishMovement(committed));
                }
                None => {}
            }
        }
        if prepared.continuation.is_some() {
            tracing::trace!(
                player = %player.gameprofile.name,
                input_tick = prepared.input.tick.0,
                "Committed Bedrock movement on its region"
            );
        } else {
            tracing::trace!(
                player = %player.gameprofile.name,
                input_tick = prepared.input.tick.0,
                "Prepared Bedrock movement on its region"
            );
        }
        queued.movement = Some(prepared);
        RegionalMovePreparation::Deferred
    }

    fn deferred_inline_action(
        &self,
        player: &Arc<Player>,
        server: &Server,
        input: &SPlayerAuthInput,
        deadline: TickDeadline,
        (stamp, position_changed): (RegionalMoveStamp, bool),
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> Option<&'static str> {
        if let Some(action) = Self::inline_mining_action(input) {
            let world = player.world();
            return self
                .try_apply_regional_mining_action(player, server, deadline, action, &|chunk| {
                    owns(chunk) && stamp.is_current(player, &world)
                })
                .is_none()
                .then_some("mining");
        }
        if let Some(click) = Self::inline_block_use(input) {
            let world = player.world();
            return self
                .try_apply_regional_block_use(player, server, click, &|chunk| {
                    owns(chunk) && stamp.is_current(player, &world)
                })
                .is_none()
                .then_some("block interaction");
        }
        (position_changed
            && input.item_stack_request.as_ref().is_some_and(|request| {
                self.try_complete_moving_inventory(player, server, request, stamp, owns)
                    .is_none()
            }))
        .then_some("inventory")
    }

    fn try_complete_moving_inventory(
        &self,
        player: &Player,
        server: &Server,
        request: &ItemStackRequest,
        stamp: RegionalMoveStamp,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> Option<()> {
        let _checkpoint = server.try_entity_save_guard()?;
        let world = player.world();
        player.try_edit_at_regional_move(stamp, &world, || {
            self.try_apply_regional_inventory_request(player, server, request, || {
                !self.is_closed()
                    && owns(player.get_entity().chunk_pos.load())
                    && stamp.is_current(player, &world)
            })
        })
    }

    fn try_regional_action(
        &self,
        player: &Arc<Player>,
        server: &Server,
        deadline: TickDeadline,
        packet: &RawPacket,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> Option<()> {
        if Self::can_route_mining_action(packet) {
            return self.try_regional_mining_action(player, server, deadline, packet, owns);
        }
        if Self::can_route_block_use(packet) {
            return self.try_regional_block_use(player, server, packet, owns);
        }
        let owns_player = || owns(player.get_entity().chunk_pos.load());
        if Self::can_route_inventory_screen(packet) {
            self.try_regional_inventory_screen(player, server, packet, owns_player)
        } else if Self::can_route_hotbar(packet) {
            self.try_regional_hotbar_selection(player, server, packet, owns_player)
        } else {
            self.try_regional_inventory_request(player, server, packet, owns_player)
        }
    }

    pub(crate) fn drain_regional_input(
        &self,
        player: &Arc<Player>,
        region: &mut RegionalMoveContext<'_>,
        deadline: TickDeadline,
        owns: impl Fn(Vector2<i32>) -> bool,
        mut chunk_entered: impl FnMut(Vector2<i32>),
    ) -> bool {
        let server = region.server;
        let extent = region.extent;
        let Ok(mut head) = self.activity.inbound_head.try_lock() else {
            return true;
        };
        for _ in 0..REGIONAL_PACKET_BUDGET {
            if !owns(player.get_entity().chunk_pos.load()) {
                return true;
            }
            if !self.is_current_protocol()
                || server.plugin_manager.has_handlers::<PacketReceivedEvent>()
                || server.plugin_manager.has_handlers::<PacketSentEvent>()
            {
                return false;
            }
            let was_waiting = head.as_ref().is_some_and(|packet| !packet.inspected_only);
            let Some(mut queued) = head
                .take()
                .or_else(|| self.activity.inbound_queue.pop().map(Into::into))
            else {
                return false;
            };
            queued.inspected_only = false;
            if !self.input_is_current(queued.packet.id, queued.epoch) {
                continue;
            }
            if queued.arrival_motion || queued.waiting_storage.is_some() {
                *head = Some(queued);
                return false;
            }
            // Keep the first world-owned packet ahead of everything behind it.
            if !Self::is_regional_reply(queued.packet.id) {
                let owns_player = || owns(player.get_entity().chunk_pos.load());
                if !was_waiting
                    && self
                        .try_regional_action(player, server, deadline, &queued.packet, &owns)
                        .is_some()
                {
                    continue;
                }
                if queued
                    .movement
                    .as_ref()
                    .is_some_and(|movement| movement.continuation.is_some())
                {
                    *head = Some(queued);
                    return false;
                }
                let movement = Self::can_prepare_movement(&queued.packet);
                if movement
                    && self.try_regional_teleport_input(player, &queued.packet.payload, owns_player)
                {
                    continue;
                }
                if movement && !was_waiting {
                    use RegionalMovePreparation::{Consumed, Deferred, DeferredAction, Unprepared};

                    let entity = player.get_entity();
                    let previous = entity.chunk_pos.load();
                    let result = self.route_move(player, region, deadline, &mut queued, &owns);
                    let current = entity.chunk_pos.load();
                    if previous != current && matches!(result, Consumed | DeferredAction) {
                        chunk_entered(current);
                    }
                    match result {
                        Consumed => continue,
                        Deferred | DeferredAction => {
                            *head = Some(queued);
                            return false;
                        }
                        Unprepared => {}
                    }
                }
                if !was_waiting
                    && Self::can_prepare_attack(&queued.packet)
                    && let Some(attack) =
                        self.prepare_attack(player, &queued.packet.payload, extent, &owns)
                {
                    tracing::trace!(player = %player.gameprofile.name, "Prepared Bedrock melee attack on its region");
                    queued.attack = Some(attack);
                }
                let payload = (movement && !was_waiting).then(|| queued.packet.payload.clone());
                *head = Some(queued);
                if was_waiting {
                    return false;
                }
                // The world can take the raw packet while the region decodes its copy.
                drop(head);
                if let Some(payload) = payload {
                    self.prepare_pending_movement(player, &payload, extent, &owns);
                }
                return false;
            }
            self.handle_regional_reply(player, &queued.packet);
        }
        !self.activity.inbound_queue.is_empty()
    }

    fn prepare_pending_movement(
        &self,
        player: &Player,
        payload: &bytes::Bytes,
        extent: &RegionChunks,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) {
        if let Some(movement) = self.prepare_movement(player, payload, extent, owns)
            && let Ok(mut head) = self.activity.inbound_head.try_lock()
            && let Some(pending) = head.as_mut()
            && pending.packet.id == SPlayerAuthInput::PACKET_ID
            && std::ptr::eq(pending.packet.payload.as_ref(), payload.as_ref())
        {
            tracing::trace!(
                player = %player.gameprofile.name,
                input_tick = movement.input.tick.0,
                "Prepared Bedrock movement on its region"
            );
            pending.movement = Some(movement);
        }
    }
}

#[cfg(test)]
mod cloud_tests;

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use futures::future::BoxFuture;
    use sculith_config::{
        AdvancedConfiguration, BasicConfiguration, telemetry::TelemetryConfig, world::WorldPreset,
    };
    use sculith_data::{
        Block, effect::StatusEffect, entity::EntityType, item::Item, item_stack::ItemStack,
        potion::Effect,
    };
    use sculith_inventory::screen_handler::ScreenHandler;
    use sculith_protocol::{
        bedrock::{
            client::{CMobEffect, CMovePlayer, update_attributes::CUpdateAttributes},
            network_item::{
                ContainerName, FullContainerName, NetworkItemDescriptor, NetworkItemStackDescriptor,
            },
            server::{
                container_close::SContainerClose,
                interact::{Action, SInteract},
                item_stack_request::ItemStackRequestSlotInfo,
                mob_equipment::SMobEquipment,
                player_action::PlayerActionType,
                player_auth_input::InputData,
                player_hotbar::SPlayerHotbar,
            },
        },
        codec::{var_int::VarInt, var_uint::VarUInt, var_ulong::VarULong},
        serial::PacketWrite,
    };
    use sculith_util::{GameMode, Hand, math::vector3::Vector3};
    use sculith_world::world::BlockFlags;
    use std::{
        sync::{Mutex, atomic::AtomicBool, mpsc},
        time::{Duration, Instant},
    };

    use crate::{
        data::VanillaData,
        entity::{Entity, interaction::InteractionEntity, player::PlayerInput},
        net::{ClientPlatform, GameProfile, PlayerConfig, packet_limiter::PacketRateLimiter},
        plugin::{EventHandler, api::events::EventPriority},
    };

    const TICK_PERIOD: Duration = Duration::from_millis(50);

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn checkpoint_busy_chest_request_preserves_order_until_it_can_commit()
    -> Result<(), Box<dyn std::error::Error>> {
        check_deferred_chest_request(false).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replacing_a_chest_rejects_its_parked_request_batch()
    -> Result<(), Box<dyn std::error::Error>> {
        check_deferred_chest_request(true).await
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the test exercises a real chest and packet order"
    )]
    async fn check_deferred_chest_request(
        replace_chest: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            block::entities::chest::ChestBlockEntity,
            plugin::api::events::inventory::inventory_interact::InventoryInteractEvent,
        };
        use sculith_inventory::{Inventory, generic_container_screen_handler::create_generic_9x3};
        use sculith_protocol::bedrock::client::item_stack_response::CItemStackResponse;
        use sculith_util::text::TextComponent;
        use std::{
            io::Error,
            sync::{PoisonError, atomic::AtomicUsize},
        };

        #[derive(Default)]
        struct InventoryAuthorization(AtomicUsize);
        impl EventHandler<InventoryInteractEvent> for InventoryAuthorization {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                _: &'a mut InventoryInteractEvent,
            ) -> BoxFuture<'a, ()> {
                self.0.fetch_add(1, Relaxed);
                Box::pin(async {})
            }
        }

        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        player.set_client_loaded(true);
        player.get_entity().set_pos(Vector3::new(8.5, 100.0, 8.5));
        player.inventory.set_selected_slot(0);
        player.inventory.set_slot(10, ItemStack::EMPTY.clone());
        assert!(server.player_data_storage.is_save_enabled());
        assert!(world.level.save_enabled.load(Relaxed));

        let pos = BlockPos::new(9, 100, 8);
        world
            .level
            .loaded_chunks
            .entry(pos.chunk_position())
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(0, 0));
        world.set_block_state(&pos, Block::CHEST.default_state.id, BlockFlags::NOTIFY_ALL);
        let chest = Arc::new(ChestBlockEntity::new(pos));
        chest.set_stack(0, ItemStack::new(3, &Item::DIAMOND));
        world.add_block_entity(chest.clone());
        let screen = create_generic_9x3(1, &player.inventory, chest.clone(), player.as_ref());
        player.open_handled_screen_direct(
            Arc::new(Mutex::new(screen)),
            &TextComponent::text("Chest"),
        );
        player.open_container_pos.store(Some(pos));

        let authorization = Arc::new(InventoryAuthorization::default());
        server.plugin_manager.register::<InventoryInteractEvent, _>(
            authorization.clone(),
            EventPriority::Normal,
            true,
        );

        let request_ids: &[i32] = if replace_chest { &[-51, -53] } else { &[-51] };
        let slot = |container_name, slot_id, stack_id| ItemStackRequestSlotInfo {
            container_name: FullContainerName {
                container_name,
                dynamic_id: None,
            },
            slot_id,
            stack_id,
        };
        let mut bytes = Vec::new();
        VarUInt(request_ids.len() as u32).write(&mut bytes)?;
        for &request_id in request_ids {
            VarInt(request_id).write(&mut bytes)?;
            VarUInt(1).write(&mut bytes)?; // One action.
            VarUInt(0).write(&mut bytes)?; // Take.
            0u8.write(&mut bytes)?; // Legacy action discriminator.
            1u8.write(&mut bytes)?; // Move one item.
            slot(ContainerName::LevelEntity, 0, chest.get_stack(0).uid.get()).write(&mut bytes)?;
            slot(ContainerName::Inventory, 10, 0).write(&mut bytes)?;
            VarUInt(0).write(&mut bytes)?; // No filter strings.
            0i32.write(&mut bytes)?;
        }

        let responses = || -> Result<Vec<(i32, u8)>, Box<dyn std::error::Error>> {
            let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
            let queue = queue
                .as_mut()
                .ok_or_else(|| Error::other("missing packet receiver"))?;
            let mut responses = Vec::new();
            while let Ok(packet) = queue.try_recv() {
                if let Some((id, data)) = super::super::split_raw_packet(&packet.data)
                    && i32::from(id) == CItemStackResponse::PACKET_ID
                {
                    responses.extend(
                        CItemStackResponse::read(&mut data.as_ref())?
                            .responses
                            .into_iter()
                            .map(|response| (response.client_request_id.0, response.result)),
                    );
                }
            }
            Ok(responses)
        };
        let counts = || {
            (
                chest.get_stack(0).item_count,
                player.inventory.get_slot(10).item_count,
            )
        };
        let fence = &server.player_data_storage.checkpoint;
        let checkpoint_reader = fence
            .try_read()
            .ok_or_else(|| Error::other("fixture fence already busy"))?;
        assert!(fence.try_write().is_none());
        client.enqueue_play_input(
            &player,
            RawPacket {
                id: SItemStackRequest::PACKET_ID,
                payload: bytes.into(),
            },
        );
        client.enqueue_play_input(
            &player,
            RawPacket {
                id: SPlayerHotbar::PACKET_ID,
                payload: vec![3, 0, 1].into(),
            },
        );

        for _ in 0..3 {
            client.drain_world_input(&player, None, Some(&world), 8);
            assert_eq!(counts(), (3, 0));
            assert_eq!(player.inventory.get_selected_slot(), 0);
            assert!(responses()?.is_empty());
            let head = client
                .activity
                .inbound_head
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert!(head.is_some());
        }
        assert_eq!(authorization.0.load(Relaxed), 1);
        let replacement = replace_chest.then(|| {
            let replacement = Arc::new(ChestBlockEntity::new(pos));
            replacement.set_stack(0, ItemStack::new(7, &Item::DIAMOND));
            world.add_block_entity(replacement.clone());
            replacement
        });
        drop(checkpoint_reader);

        let replies = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                client.drain_world_input(&player, None, Some(&world), 1);
                let received = responses()?;
                if !received.is_empty() {
                    break Ok::<_, Box<dyn std::error::Error>>(received);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await??;
        let expected_counts = replacement.map_or_else(
            || {
                assert_eq!(player.inventory.get_slot(10).item, &Item::DIAMOND);
                (2, 1)
            },
            |replacement| {
                assert_eq!(replacement.get_stack(0).item_count, 7);
                (3, 0)
            },
        );
        assert_eq!(counts(), expected_counts);
        assert_eq!(player.inventory.get_selected_slot(), 0);
        assert_eq!(
            replies,
            request_ids
                .iter()
                .map(|&id| (id, u8::from(replace_chest)))
                .collect::<Vec<_>>()
        );

        client.drain_world_input(&player, None, Some(&world), 8);
        assert_eq!(player.inventory.get_selected_slot(), 3);
        assert_eq!(counts(), expected_counts);
        assert_eq!(authorization.0.load(Relaxed), 1);
        assert!(responses()?.is_empty());

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn prepared_bedrock_attack_requires_the_current_target_and_region() {
        use crate::world::RegionLayout;

        let folder = tempfile::tempdir().unwrap();
        let world = crate::entity::ai::test_support::world(&folder);
        let origin = Vector2::new(0, 0);
        let same_region = Vector2::new(1, 0);
        let elsewhere = Vector2::new(2, 0);
        let extent: RegionChunks = Arc::from([origin, same_region]);
        let other_extent: RegionChunks = Arc::from([elsewhere]);
        let set_regions = |expected: RegionChunks| {
            world
                .region_layout
                .store(Arc::new(RegionLayout::from_active(
                    [(origin, 1), (same_region, 1), (elsewhere, 2)]
                        .into_iter()
                        .collect(),
                    [(1, expected), (2, other_extent.clone())]
                        .into_iter()
                        .collect(),
                )));
        };
        set_regions(extent.clone());

        let target: Arc<dyn EntityBase> = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(8.0, 64.0, 8.0),
            &EntityType::INTERACTION,
        ));
        world.entities.store(Arc::new(vec![target.clone()]));
        let matches = || prepared_attack_target_is_current(&world, &extent, &target);
        assert!(matches());

        target.get_entity().set_pos(Vector3::new(24.0, 64.0, 8.0));
        assert!(matches());
        target.get_entity().set_pos(Vector3::new(40.0, 64.0, 8.0));
        assert!(!matches());
        target.get_entity().set_pos(Vector3::new(24.0, 64.0, 8.0));
        assert!(matches());

        set_regions(Arc::from([origin, same_region]));
        assert!(!matches());
        set_regions(extent.clone());
        let entities = world.entities.swap(Arc::new(Vec::new()));
        assert!(!matches());
        world.entities.store(entities);
        assert!(matches());
    }

    #[derive(Default)]
    struct HealthPacketObserver(AtomicBool);

    impl EventHandler<PacketSentEvent> for HealthPacketObserver {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.packet_id == CUpdateAttributes::PACKET_ID {
                    assert!(event.player.abilities.try_lock().is_ok());
                    assert_eq!(event.player.get_exhaustion(), 1.0);
                    self.0.store(true, Relaxed);
                }
            })
        }
    }

    struct TeleportPacketObserver {
        delayed_x: f32,
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl EventHandler<PacketSentEvent> for TeleportPacketObserver {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.packet_id != CMovePlayer::PACKET_ID {
                    return;
                }
                let mut packet = CMovePlayer::read(&mut event.payload.as_ref()).unwrap();
                if packet.mode != CMovePlayer::MODE_TELEPORT {
                    return;
                }
                if packet.position.x == self.delayed_x {
                    self.entered.send(()).unwrap();
                    self.release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap();
                } else {
                    // A hook can replace the primary frame with an edited teleport.
                    packet.position.x += 0.25;
                    let mut payload = Vec::new();
                    packet.write(&mut payload).unwrap();
                    event.extra_packets.push((event.packet_id, payload.into()));
                    event.cancelled = true;
                }
            })
        }
    }

    fn tick_region(world: &Arc<World>, pos: Vector2<i32>, at: Instant) {
        let layout = world.region_layout.load();
        let owner = layout.owner(pos).unwrap();
        world.advance_region_time(
            owner,
            layout.chunks(owner).unwrap(),
            TickDeadline {
                at,
                period: TICK_PERIOD,
            },
        );
    }

    fn verify_personal_inventory_after_handoff(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        origin: Vector2<i32>,
        destination: Vector2<i32>,
    ) {
        let position = |chunk: Vector2<i32>| {
            Vector3::new(
                f64::from(chunk.x) * 16.0 + 8.0,
                100.0,
                f64::from(chunk.y) * 16.0 + 8.0,
            )
        };
        let open = || RawPacket {
            id: SInteract::PACKET_ID,
            payload: vec![Action::OpenInventory as u8, 0, 0].into(),
        };
        let close = || RawPacket {
            id: SContainerClose::PACKET_ID,
            payload: vec![0, 0xff, 0].into(),
        };
        let saved = player.get_entity().pos.load();
        let was_loaded = player.has_client_loaded();
        let was_open = client.inventory_opened.swap(false, Relaxed);
        player.set_client_loaded(true);
        player.get_entity().set_pos(position(origin));

        client.enqueue_play_input(player, open());
        player.get_entity().set_pos(position(destination));
        let at = Instant::now();
        tick_region(world, origin, at);
        assert!(!client.inventory_opened.load(Relaxed));
        tick_region(world, destination, at);
        assert!(client.inventory_opened.load(Relaxed));

        client.enqueue_play_input(player, open());
        client.enqueue_play_input(player, close());
        tick_region(world, destination, at + TICK_PERIOD);
        assert!(!client.inventory_opened.load(Relaxed));
        client.enqueue_play_input(player, open());
        tick_region(world, destination, at + TICK_PERIOD * 2);
        assert!(client.inventory_opened.load(Relaxed));

        let (cursor, ingredient) = {
            let handler = player.player_screen_handler.lock().unwrap();
            let behaviour = handler.get_behaviour();
            (behaviour.cursor_stack.clone(), behaviour.slots[1].clone())
        };
        let previous = std::mem::replace(
            &mut *cursor.lock().unwrap(),
            ItemStack::new(2, &Item::STICK),
        );
        let previous_ingredient = ingredient.get_cloned_stack();
        ingredient.set_stack(ItemStack::new(3, &Item::STICK));
        let inventory = &player.inventory;
        let selected = inventory.get_selected_slot();
        inventory.set_selected_slot(0);
        let previous_slot = inventory.get_slot(9);
        inventory.set_slot(9, ItemStack::new(1, &Item::STICK));
        client.enqueue_play_input(player, close());
        tick_region(world, destination, at + TICK_PERIOD * 3);
        assert!(!client.inventory_opened.load(Relaxed));
        assert!(cursor.lock().unwrap().is_empty());
        assert!(ingredient.get_cloned_stack().is_empty());
        assert_eq!(inventory.get_slot(9).item_count, 6);

        client.enqueue_play_input(player, open());
        tick_region(world, destination, at + TICK_PERIOD * 4);
        let held_before = inventory.held_item();
        inventory.set_held_item(ItemStack::new(1, &Item::STICK));
        *cursor.lock().unwrap() = ItemStack::new(1, &Item::STICK);
        client.enqueue_play_input(player, close());
        tick_region(world, destination, at + TICK_PERIOD * 5);
        assert!(client.inventory_opened.load(Relaxed));
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        assert_eq!(cursor.lock().unwrap().item_count, 1);
        inventory.set_held_item(held_before);
        inventory.set_slot(9, previous_slot);
        inventory.set_selected_slot(selected);
        *cursor.lock().unwrap() = previous;
        client.drain_world_input(player, None, Some(world), 8);
        assert!(!client.inventory_opened.load(Relaxed));
        ingredient.set_stack(previous_ingredient);

        client.inventory_opened.store(was_open, Relaxed);
        player.set_client_loaded(was_loaded);
        player.get_entity().set_pos(saved);
    }

    fn verify_hotbar_selection_after_handoff(
        world: &Arc<World>,
        server: &Arc<Server>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        origin: Vector2<i32>,
        destination: Vector2<i32>,
    ) {
        let position = |chunk: Vector2<i32>| {
            Vector3::new(
                f64::from(chunk.x) * 16.0 + 8.0,
                100.0,
                f64::from(chunk.y) * 16.0 + 8.0,
            )
        };
        let saved_position = player.get_entity().pos.load();
        let was_loaded = player.has_client_loaded();
        player.set_client_loaded(true);
        player.get_entity().set_pos(position(origin));
        let inventory = &player.inventory;
        let old_slot = inventory.get_selected_slot();
        let saved: [ItemStack; 4] = {
            let mut main = inventory.main_inventory.write().unwrap();
            let stocks = [
                &Item::STONE,
                &Item::DIRT,
                &Item::COBBLESTONE,
                &Item::IRON_SWORD,
            ];
            std::array::from_fn(|slot| {
                std::mem::replace(&mut main[slot], ItemStack::new(1, stocks[slot]))
            })
        };
        inventory.set_selected_slot(0);
        let hotbar = |slot| RawPacket {
            id: SPlayerHotbar::PACKET_ID,
            payload: vec![slot, 0, 1].into(),
        };
        client.enqueue_play_input(player, hotbar(1));
        player.get_entity().set_pos(position(destination));
        let at = Instant::now();
        tick_region(world, origin, at);
        assert_eq!(inventory.get_selected_slot(), 0);
        tick_region(world, destination, at);
        assert_eq!(inventory.get_selected_slot(), 1);
        assert_eq!(inventory.held_item().item, &Item::DIRT);

        let mut equipment = Vec::new();
        VarULong(player.entity_id() as u64)
            .write(&mut equipment)
            .unwrap();
        NetworkItemStackDescriptor::default()
            .write(&mut equipment)
            .unwrap();
        equipment.extend([2, 2, 0]);
        client.enqueue_play_input(
            player,
            RawPacket {
                id: SMobEquipment::PACKET_ID,
                payload: equipment.into(),
            },
        );
        client.enqueue_play_input(player, hotbar(3));
        tick_region(world, destination, at + TICK_PERIOD);
        assert_eq!(inventory.get_selected_slot(), 2);
        assert_eq!(inventory.held_item().item, &Item::COBBLESTONE);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        client.drain_world_input(player, None, Some(world), 8);
        assert_eq!(inventory.get_selected_slot(), 3);

        for (current, previous) in inventory
            .main_inventory
            .write()
            .unwrap()
            .iter_mut()
            .zip(saved)
        {
            *current = previous;
        }
        client.select_hotbar_slot(server, player, old_slot, 0);
        player.set_client_loaded(was_loaded);
        player.get_entity().set_pos(saved_position);
    }

    fn verify_food_finish_refreshes_index_after_handoff(
        world: &Arc<World>,
        server: &Server,
        player: &Arc<Player>,
        client: &BedrockClient,
        origin: Vector2<i32>,
        destination: Vector2<i32>,
    ) {
        let position = |chunk: Vector2<i32>| {
            Vector3::new(
                f64::from(chunk.x) * 16.0 + 8.0,
                100.0,
                f64::from(chunk.y) * 16.0 + 8.0,
            )
        };
        let hunger = &player.hunger_manager;
        let living = &player.living_entity;
        let food = || {
            (
                player.get_food_level(),
                player.inventory.held_item().item_count,
            )
        };
        let saved_hunger = (hunger.level.load(), hunger.saturation.load());
        let saved_item = player.inventory.held_item();
        let saved_position = player.get_entity().pos.load();
        let was_loaded = player.has_client_loaded();
        player.set_client_loaded(true);
        player.get_entity().set_pos(position(origin));
        hunger.level.store(10);
        hunger.saturation.store(0.0);
        let apple = ItemStack::new(1, &Item::APPLE);
        player.inventory.set_held_item(apple.clone());
        living.start_bedrock_consumable(server, player, client, Hand::Right, apple);
        assert_eq!(
            client.food_use_slot(),
            Some(player.inventory.get_selected_slot())
        );
        living.item_use_time.store(2, Relaxed);
        let first = Instant::now() + TICK_PERIOD;
        tick_region(world, origin, first);
        assert_eq!(living.item_use_time.load(Relaxed), 1);

        player.get_entity().set_pos(position(destination));
        tick_region(world, destination, first);
        assert_eq!(food(), (10, 1));

        // Replacing the registry leaves the previously indexed generation stale.
        let previous = world.entities.load_full();
        let marker = InteractionEntity::new(Entity::new(
            world.clone(),
            position(destination),
            &EntityType::INTERACTION,
        ));
        let due = first + TICK_PERIOD;
        tick_region(world, origin, due);
        world.entities.store(Arc::new(vec![marker]));
        tick_region(world, destination, due);
        assert_eq!(food(), (14, 0));
        tick_region(world, destination, due + TICK_PERIOD);
        assert_eq!(food(), (14, 0));

        world.entities.store(previous);
        player.set_client_loaded(was_loaded);
        player.get_entity().set_pos(saved_position);
        player.inventory.set_held_item(saved_item);
        hunger.level.store(saved_hunger.0);
        hunger.saturation.store(saved_hunger.1);
    }

    fn verify_pickup_timer_handoff(
        world: &Arc<World>,
        player: &Arc<Player>,
        origin: Vector2<i32>,
        destination: Vector2<i32>,
    ) {
        let before_pickup = Instant::now();
        assert!(player.begin_experience_pickup());
        let delay = || *player.experience_pick_up_delay.lock().unwrap();
        tick_region(world, origin, before_pickup);
        assert_eq!(delay(), 2);

        let first = Instant::now() + TICK_PERIOD;
        tick_region(world, origin, first);
        assert_eq!(delay(), 1);
        assert!(!player.begin_experience_pickup());

        let next = first + TICK_PERIOD;
        player.get_entity().set_pos(Vector3::new(8.0, 100.0, 8.0));
        tick_region(world, destination, first);
        assert_eq!(delay(), 1);
        tick_region(world, destination, next);
        assert_eq!(delay(), 0);
        tick_region(world, origin, next);
        assert_eq!(delay(), 0);
        assert!(player.begin_experience_pickup());
    }

    fn verify_item_cooldown_handoff(
        world: &Arc<World>,
        server: &Server,
        player: &Arc<Player>,
        client: &BedrockClient,
        origin: Vector2<i32>,
        destination: Vector2<i32>,
    ) {
        let original_pos = player.get_entity().pos.load();
        let before_start = Instant::now();
        player.start_cooldown("minecraft:ender_pearl".into(), 4);
        player.start_cooldown("shield".into(), 2);
        let remaining = || player.get_item_cooldown("minecraft:ender_pearl");
        tick_region(world, origin, before_start);
        assert_eq!(remaining(), Some(4));

        let first = Instant::now() + TICK_PERIOD;
        tick_region(world, origin, first);
        tick_region(world, origin, first);
        assert_eq!(remaining(), Some(3));
        assert_eq!(player.get_cooldown("minecraft:ender_pearl"), 0.75);
        assert_eq!(player.get_item_cooldown("shield"), Some(1));

        player.get_entity().set_pos(Vector3::new(520.0, 100.0, 8.0));
        let next = first + TICK_PERIOD;
        tick_region(world, origin, next);
        tick_region(world, destination, first);
        assert_eq!(remaining(), Some(3));
        tick_region(world, destination, next);
        assert_eq!(remaining(), Some(2));
        assert!(!player.is_on_cooldown("shield"));

        client.tick_item_cooldowns(server, player, None);
        assert_eq!(remaining(), Some(1));
        client.tick_item_cooldowns(server, player, None);
        assert_eq!(remaining(), None);
        assert!(!player.is_on_cooldown("minecraft:ender_pearl"));
        player.get_entity().set_pos(original_pos);
    }

    fn verify_status_effect_handoff(
        world: &Arc<World>,
        server: &Server,
        player: &Arc<Player>,
        regions: [Vector2<i32>; 2],
        refresh: impl Fn(bool),
    ) {
        let [west, east] = regions;
        let original_pos = player.get_entity().pos.load();
        let add = |effect_type, duration| {
            player.add_effect(Effect {
                effect_type,
                duration,
                amplifier: 0,
                ambient: false,
                show_particles: effect_type == &StatusEffect::NIGHT_VISION,
                show_icon: true,
                blend: false,
            });
        };
        let duration = |effect_type| player.get_effect(effect_type).map(|effect| effect.duration);
        let night_vision = &StatusEffect::NIGHT_VISION;
        let speed = &StatusEffect::SPEED;
        add(night_vision, 3);
        add(speed, -1);

        refresh(true);
        let first = Instant::now() + TICK_PERIOD;
        tick_region(world, west, first);
        tick_region(world, west, first);
        assert_eq!(duration(night_vision), Some(2));
        assert_eq!(duration(speed), Some(-1));

        refresh(false);
        player.get_entity().set_pos(Vector3::new(520.0, 100.0, 8.0));
        let next = first + TICK_PERIOD;
        tick_region(world, west, next);
        tick_region(world, east, first);
        assert_eq!(duration(night_vision), Some(2));
        tick_region(world, east, next);
        assert_eq!(duration(night_vision), Some(1));
        player.tick_with_deadline(
            server,
            Some(TickDeadline {
                at: next,
                period: TICK_PERIOD,
            }),
        );
        assert_eq!(duration(night_vision), Some(1));
        tick_region(world, east, next + TICK_PERIOD);
        assert_eq!(duration(night_vision), Some(0));
        let expires = next + TICK_PERIOD * 2;
        tick_region(world, east, expires);
        assert_eq!(duration(night_vision), None);
        tick_region(world, east, expires);
        player.tick_with_deadline(
            server,
            Some(TickDeadline {
                at: expires,
                period: TICK_PERIOD,
            }),
        );
        let client = player.client.bedrock().unwrap();
        let mut outgoing = client.outgoing_packet_queue_recv.try_lock().unwrap();
        let receiver = outgoing.as_mut().unwrap();
        let removals = std::iter::from_fn(|| receiver.try_recv().ok())
            .filter(|outgoing| {
                let (id, payload) = super::super::split_raw_packet(&outgoing.data).unwrap();
                if i32::from(id) != CMobEffect::PACKET_ID {
                    return false;
                }
                let body = &mut payload.as_ref();
                VarULong::read(body).unwrap().0 == player.entity_id() as u64
                    && u8::read(body).unwrap() == CMobEffect::EVENT_REMOVE
                    && VarInt::read(body).unwrap().0 == 16
            })
            .count();
        assert_eq!(removals, 1);
        drop(outgoing);

        let poison = &StatusEffect::POISON;
        add(night_vision, 3);
        add(poison, 40);
        tick_region(world, east, next + TICK_PERIOD * 3);
        assert_eq!(duration(night_vision), Some(3));
        assert_eq!(duration(poison), Some(40));
        player.tick_with_deadline(server, None);
        assert_eq!(duration(night_vision), Some(2));
        assert_eq!(duration(poison), Some(39));
        player.remove_all_effects();
        player.get_entity().set_pos(original_pos);
    }

    async fn verify_mining_clock(
        world: &Arc<World>,
        server: &Server,
        player: &Arc<Player>,
        client: &BedrockClient,
        chunk: Vector2<i32>,
    ) {
        let terrain = world.level.read_chunk_sync(&chunk, Arc::clone).unwrap();
        let target = BlockPos::new(9, 100, 8);
        let dirt = Block::DIRT.default_state.id;
        let stone = Block::STONE.default_state.id;
        let set_target = |state| terrain.set_block_absolute_y(9, 100, 8, state);
        set_target(dirt);
        player.mining.store(true, Relaxed);
        *player.mining_pos.lock().unwrap() = target;
        let at = Instant::now();
        let step = TickDeadline {
            at,
            period: TICK_PERIOD,
        };
        assert_eq!(
            client.tick_mining_clock(server, player, world, target, dirt, Some(step)),
            Some(1)
        );
        // Background chunk work can temporarily prevent the region from reading
        // the block. Keep the deadline fixed while waiting for that work.
        let advance_mining = |deadline, expected| async move {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    tick_region(world, chunk, deadline);
                    if client.mining_prediction_ticks(server, player, world, target, dirt, 1)
                        == expected
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("regional mining should finish once the chunk can be read");
        };
        advance_mining(at + TICK_PERIOD, Some(2)).await;
        tick_region(world, chunk, at + TICK_PERIOD);
        assert_eq!(
            client.mining_prediction_ticks(server, player, world, target, dirt, 1),
            Some(2)
        );
        client.enqueue_play_input(
            player,
            RawPacket {
                id: -1,
                payload: bytes::Bytes::new(),
            },
        );
        let repeated = TickDeadline {
            at: at + TICK_PERIOD,
            period: TICK_PERIOD,
        };
        assert_eq!(
            client.tick_mining_clock(server, player, world, target, dirt, Some(repeated)),
            Some(1)
        );
        assert!(client.activity.inbound_queue.pop().is_some());
        assert_eq!(
            client.tick_mining_clock(server, player, world, target, dirt, Some(repeated)),
            Some(2)
        );

        set_target(stone);
        advance_mining(at + TICK_PERIOD * 2, None).await;
        assert_eq!(
            client.mining_prediction_ticks(server, player, world, target, stone, 1),
            None
        );
        set_target(dirt);
        assert_eq!(
            client.tick_mining_clock(server, player, world, target, dirt, Some(repeated)),
            None
        );
        player.reset_mining();
    }

    fn queue_mining_action(
        client: &BedrockClient,
        player: &Arc<Player>,
        action: PlayerActionType,
        target: BlockPos,
    ) {
        use sculith_protocol::bedrock::server::player_action::SPlayerAction;

        let mut payload = Vec::new();
        VarULong(u64::try_from(player.entity_id()).unwrap())
            .write(&mut payload)
            .unwrap();
        VarInt(action as i32).write(&mut payload).unwrap();
        target.write(&mut payload).unwrap();
        target.write(&mut payload).unwrap();
        VarInt(1).write(&mut payload).unwrap();
        client.enqueue_play_input(
            player,
            RawPacket {
                id: SPlayerAction::PACKET_ID,
                payload: payload.into(),
            },
        );
    }

    type DamageStart = (uuid::Uuid, BlockPos, sculith_data::BlockId, bool);

    struct MiningDamageProbe {
        starts: mpsc::Sender<DamageStart>,
        instant: Vec<BlockPos>,
        denied: Option<BlockPos>,
    }

    impl EventHandler<crate::plugin::block::block_damage::BlockDamageEvent> for MiningDamageProbe {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut crate::plugin::block::block_damage::BlockDamageEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                assert!(
                    self.starts
                        .send((
                            event.player.gameprofile.id,
                            event.block_pos,
                            event.block.id,
                            event.insta_break,
                        ))
                        .is_ok()
                );
                if self.instant.contains(&event.block_pos) {
                    event.insta_break = true;
                }
                if self.denied == Some(event.block_pos) {
                    event.cancelled = true;
                }
            })
        }
    }

    struct MiningBreakProbe {
        breaks: mpsc::Sender<BlockPos>,
        denied: BlockPos,
    }

    impl EventHandler<crate::plugin::block::block_break::BlockBreakEvent> for MiningBreakProbe {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut crate::plugin::block::block_break::BlockBreakEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                assert!(self.breaks.send(event.block_position).is_ok());
                if event.block_position == self.denied {
                    event.cancelled = true;
                }
            })
        }
    }

    fn seed_mining_input_region(world: &Arc<World>, player: &Player) -> Vector2<i32> {
        let chunk = Vector2::new(0, 0);
        world
            .level
            .loaded_chunks
            .entry(chunk)
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(0, 0));
        world
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(chunk);
        player.set_client_loaded(true);
        player
            .permission_lvl
            .store(sculith_util::permission::PermissionLvl::Four);
        let entity = player.get_entity();
        entity.set_pos(Vector3::new(8.25, 100.0, 8.5));
        entity.on_ground.store(true, Relaxed);
        player
            .inventory
            .set_held_item(ItemStack::new(1, &Item::IRON_PICKAXE));
        world.update_active_chunks();
        world.tick_chunks();
        chunk
    }

    fn mining_corrections(
        client: &BedrockClient,
    ) -> Result<Vec<(BlockPos, u32)>, Box<dyn std::error::Error>> {
        use sculith_protocol::bedrock::client::CUpdateBlock;

        let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
        let queue = queue.as_mut().ok_or("missing test packet receiver")?;
        let mut updates = Vec::new();
        while let Ok(packet) = queue.try_recv() {
            if let Some((id, data)) = super::super::split_raw_packet(&packet.data)
                && i32::from(id) == CUpdateBlock::PACKET_ID
            {
                let mut payload = data.as_ref();
                updates.push((
                    BlockPos::read(&mut payload)?,
                    VarUInt::read(&mut payload)?.0,
                ));
            }
        }
        Ok(updates)
    }

    fn assert_single_stone_damage(
        starts: &mpsc::Receiver<DamageStart>,
        player: &Player,
        target: BlockPos,
    ) -> Result<(), mpsc::TryRecvError> {
        assert_eq!(
            starts.try_recv()?,
            (player.gameprofile.id, target, Block::STONE.id, false)
        );
        assert!(starts.try_recv().is_err());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn early_bedrock_mining_restores_wet_chest_pair_without_breaking()
    -> Result<(), Box<dyn std::error::Error>> {
        use PlayerActionType::{PredictDestroyBlock, StartDestroyBlock, StopDestroyBlock};
        use sculith_data::{
            BlockState,
            block_properties::{ChestLikeProperties, ChestType, HorizontalFacing},
        };
        use sculith_protocol::{
            bedrock::client::{CBlockActorData, CUpdateBlock},
            serial::PacketReadSlice,
        };

        let directory = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&directory).await;
        seed_mining_input_region(&world, &player);
        player.get_entity().set_pos(Vector3::new(13.5, 100.0, 8.5));
        player
            .inventory
            .set_held_item(ItemStack::new(1, &Item::STONE_PICKAXE));
        let west = BlockPos::new(15, 100, 8);
        let east = BlockPos::new(16, 100, 8);
        world
            .level
            .loaded_chunks
            .entry(east.chunk_position())
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(1, 0));
        let [left, right] = [ChestType::Left, ChestType::Right].map(|kind| {
            ChestLikeProperties {
                facing: HorizontalFacing::North,
                r#type: kind,
                waterlogged: true,
            }
            .to_state_id(&Block::COPPER_CHEST)
        });
        for (pos, state) in [(west, left), (east, right)] {
            world.set_block_state(&pos, state, BlockFlags::FORCE_STATE);
            assert!(world.get_block_entity(&pos).is_some());
        }
        let apply = |action| {
            queue_mining_action(&client, &player, action, west);
            client.drain_world_input(&player, None, Some(&world), 1);
        };
        for protocol in [2225, 2259] {
            client.protocol_version.store(protocol, Relaxed);
            apply(StartDestroyBlock);
            assert!(player.mining.load(Relaxed));
            let _ = mining_corrections(&client)?;
            // No clock advance. Prediction keeps the session alive, stop cancels it.
            for (action, active) in [(PredictDestroyBlock, true), (StopDestroyBlock, false)] {
                apply(action);
                assert_eq!(player.mining.load(Relaxed), active);
                assert_eq!(world.get_block_state_id(&west), left);
                assert_eq!(world.get_block_state_id(&east), right);
                let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
                let receiver = queue.as_mut().ok_or("missing test packet receiver")?;
                let mut layers = Vec::new();
                let mut links = 0;
                while let Ok(packet) = receiver.try_recv() {
                    let (id, data) =
                        super::super::split_raw_packet(&packet.data).ok_or("invalid packet")?;
                    let mut data = data.as_ref();
                    match i32::from(id) {
                        CUpdateBlock::PACKET_ID => {
                            assert_eq!(BlockPos::read(&mut data)?, west);
                            let state = VarUInt::read(&mut data)?.0;
                            let _flags = VarUInt::read(&mut data)?;
                            let layer = VarUInt::read(&mut data)?.0;
                            assert!(data.is_empty());
                            layers.push((layer, state));
                        }
                        CBlockActorData::PACKET_ID => {
                            let actor = CBlockActorData::read_slice(&mut data)?;
                            assert_eq!(actor.block_position, west);
                            assert_eq!(actor.actor_data_tags.get_string("id"), Some("Chest"));
                            assert_eq!(actor.actor_data_tags.get_int("pairx"), Some(16));
                            assert_eq!(actor.actor_data_tags.get_int("pairz"), Some(8));
                            assert_eq!(layers.len(), 1);
                            links += 1;
                        }
                        _ => {}
                    }
                }
                assert_eq!(links, 1);
                assert_eq!(
                    layers,
                    [
                        (0, BlockState::to_be_network_id(left)),
                        (
                            1,
                            BlockState::to_be_network_id(Block::WATER.default_state.id)
                        )
                    ]
                );
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mining_correction_snapshots_actor_before_primary_packet_hook()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::{
            BlockState,
            block_properties::{ChestLikeProperties, ChestType, HorizontalFacing},
        };
        use sculith_protocol::{
            bedrock::client::{CBlockActorData, CUpdateBlock},
            serial::PacketReadSlice,
        };

        struct ReplaceChest {
            pos: BlockPos,
            primary: Vec<u8>,
        }

        impl EventHandler<PacketSentEvent> for ReplaceChest {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut PacketSentEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.packet_id == CUpdateBlock::PACKET_ID
                        && event.payload.as_ref() == self.primary.as_slice()
                    {
                        // Do not broadcast a second block update from the callback.
                        event.player.world().set_block_state(
                            &self.pos,
                            Block::BARREL.default_state.id,
                            BlockFlags::FORCE_STATE,
                        );
                    }
                })
            }
        }

        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        seed_mining_input_region(&world, &player);
        client.set_player(player.clone());
        let pos = BlockPos::new(9, 100, 8);
        let wet = ChestLikeProperties {
            facing: HorizontalFacing::North,
            r#type: ChestType::Single,
            waterlogged: true,
        }
        .to_state_id(&Block::CHEST);
        let mut primary = Vec::new();
        CUpdateBlock::new(pos, BlockState::to_be_network_id(wet)).write(&mut primary)?;
        let mut secondary = Vec::new();
        let water = BlockState::to_be_network_id(Block::WATER.default_state.id);
        CUpdateBlock::with_layer(pos, water, 1).write(&mut secondary)?;
        let hook = Arc::new(ReplaceChest { pos, primary });
        server.plugin_manager.register::<PacketSentEvent, _>(
            hook.clone(),
            EventPriority::Normal,
            true,
        );

        for protocol in [2225, 2259] {
            client.protocol_version.store(protocol, Relaxed);
            world.set_block_state(&pos, wet, BlockFlags::FORCE_STATE);
            let expected = world
                .bedrock_block_entity_data(wet, pos)
                .ok_or("missing chest")?;
            assert_eq!(expected.get_string("id"), Some("Chest"));
            let _ = mining_corrections(&client)?;
            // An unsolicited finish has zero mining progress and needs correction.
            queue_mining_action(&client, &player, PlayerActionType::StopDestroyBlock, pos);
            client.drain_world_input(&player, None, Some(&world), 1);
            client.packets_seen().await;
            let barrel = Block::BARREL.default_state.id;
            assert_eq!(world.get_block_state_id(&pos), barrel);
            let current = world
                .bedrock_block_entity_data(barrel, pos)
                .ok_or("missing barrel")?;
            assert_eq!(current.get_string("id"), Some("Barrel"));

            let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
            let receiver = queue.as_mut().ok_or("missing test packet receiver")?;
            let mut updates = Vec::new();
            while let Ok(packet) = receiver.try_recv() {
                let (id, data) =
                    super::super::split_raw_packet(&packet.data).ok_or("invalid packet")?;
                let id = i32::from(id);
                if matches!(id, CUpdateBlock::PACKET_ID | CBlockActorData::PACKET_ID) {
                    updates.push((id, data));
                }
            }
            assert_eq!(updates.len(), 3);
            assert_eq!(updates[0].0, CUpdateBlock::PACKET_ID);
            assert_eq!(updates[0].1.as_ref(), hook.primary.as_slice());
            assert_eq!(updates[1].0, CBlockActorData::PACKET_ID);
            let mut payload = updates[1].1.as_ref();
            let actor = CBlockActorData::read_slice(&mut payload)?;
            assert!(payload.is_empty());
            assert_eq!(actor.block_position, pos);
            assert!(actor.actor_data_tags.get("Items").is_none());
            assert_eq!(actor.actor_data_tags, expected);
            assert_eq!(updates[2].0, CUpdateBlock::PACKET_ID);
            assert_eq!(updates[2].1.as_ref(), secondary.as_slice());
        }
        client.clear_player();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bedrock_mining_start_respects_shared_damage_and_break_hooks()
    -> Result<(), Box<dyn std::error::Error>> {
        use PlayerActionType::{AbortDestroyBlock, ContinueDestroyBlock, StartDestroyBlock};
        use sculith_data::{BlockState, BlockStateId};

        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        let chunk = seed_mining_input_region(&world, &player);
        let [normal, instant, break_denied, damage_denied] =
            [8, 9, 10, 11].map(|z| BlockPos::new(9, 100, z));
        let stone = Block::STONE.default_state;
        for target in [normal, instant, break_denied, damage_denied] {
            world.set_block_state(&target, stone.id, BlockFlags::FORCE_STATE);
        }
        let speed = crate::block::calc_block_breaking(&player, stone, &Block::STONE);
        assert!(speed > 0.0 && speed < 1.0);
        assert_eq!(player.gamemode.load(), GameMode::Survival);
        let at = Instant::now() + TICK_PERIOD;
        let has_pending_input = || {
            client
                .activity
                .inbound_head
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        };
        queue_mining_action(&client, &player, StartDestroyBlock, normal);
        tick_region(&world, chunk, at);
        assert!(player.mining.load(Relaxed));
        assert!(!has_pending_input());
        queue_mining_action(&client, &player, AbortDestroyBlock, normal);
        tick_region(&world, chunk, at + TICK_PERIOD);
        assert!(!player.mining.load(Relaxed));

        let (starts, start_events) = mpsc::channel();
        let (breaks, break_events) = mpsc::channel();
        let manager = &server.plugin_manager;
        manager.register(
            Arc::new(MiningDamageProbe {
                starts,
                instant: vec![instant, break_denied],
                denied: Some(damage_denied),
            }),
            EventPriority::Normal,
            true,
        );
        manager.register(
            Arc::new(MiningBreakProbe {
                breaks,
                denied: break_denied,
            }),
            EventPriority::Normal,
            true,
        );
        let drain = || client.drain_world_input(&player, None, Some(&world), 1);
        let apply = |action, target| {
            queue_mining_action(&client, &player, action, target);
            drain();
        };
        queue_mining_action(&client, &player, StartDestroyBlock, normal);
        tick_region(&world, chunk, at + TICK_PERIOD * 2);
        assert!(has_pending_input());
        assert!(!player.mining.load(Relaxed));
        assert!(start_events.try_recv().is_err());
        drain();
        assert!(player.mining.load(Relaxed));
        assert_single_stone_damage(&start_events, &player, normal)?;
        apply(ContinueDestroyBlock, normal);
        assert!(player.mining.load(Relaxed));
        apply(AbortDestroyBlock, normal);
        apply(ContinueDestroyBlock, normal);
        assert!(!player.mining.load(Relaxed));
        assert!(start_events.try_recv().is_err());
        assert_eq!(world.get_block_state_id(&normal), stone.id);

        drop(mining_corrections(&client)?);
        for (target, expected) in [
            (instant, BlockStateId::AIR),
            (break_denied, stone.id),
            (damage_denied, stone.id),
        ] {
            apply(StartDestroyBlock, target);
            assert_single_stone_damage(&start_events, &player, target)?;
            assert!(!player.mining.load(Relaxed));
            assert_eq!(world.get_block_state_id(&target), expected);
        }
        assert_eq!(break_events.try_recv()?, instant);
        assert_eq!(break_events.try_recv()?, break_denied);
        assert!(break_events.try_recv().is_err());
        let updates = mining_corrections(&client)?;
        let runtime_id = BlockState::to_be_network_id(stone.id);
        assert!(updates.contains(&(damage_denied, runtime_id)));
        assert!(updates.contains(&(break_denied, runtime_id)));

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inline_bedrock_mining_start_defers_hooks_without_replaying_movement()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{entity::player::statistics::CustomStatistic, world::chunker};
        use sculith_data::BlockStateId;

        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        let chunk = seed_mining_input_region(&world, &player);
        seed_walk_floor(&world, 7..=9);
        let entity = player.get_entity();
        let wire = player.bedrock_pos().to_f32_lossy();
        entity.set_pos(player.feet_from_bedrock_pos(wire.to_f64()));
        entity.next_step.store(100.0);
        client.client_delta.store(Vector3::new(0.0, -0.08, 0.0));
        world
            .entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), &world);
        chunker::update_position(&player);

        let target = BlockPos::new(9, 100, 10);
        let stone = Block::STONE.default_state.id;
        world.set_block_state(&target, stone, BlockFlags::FORCE_STATE);
        let (starts, start_events) = mpsc::channel();
        server.plugin_manager.register(
            Arc::new(MiningDamageProbe {
                starts,
                instant: vec![target],
                denied: None,
            }),
            EventPriority::Normal,
            true,
        );
        let moved = wire.x + 0.25;
        let distance = || player.get_custom_stat(CustomStatistic::WalkOneCm);
        let previous = distance();
        client.enqueue_play_input(
            &player,
            auth_input_packet(
                Vector3::new(moved, wire.y, wire.z),
                client.input_tick.load(Relaxed) + 1,
                entity.yaw.load(),
                &[InputData::VerticalCollision, InputData::PerformBlockActions],
                None,
                None,
                &[(PlayerActionType::StartDestroyBlock, target)],
            ),
        );
        tick_region(&world, chunk, Instant::now() + TICK_PERIOD);
        assert_eq!(entity.pos.load().x, f64::from(moved));
        assert_eq!(distance() - previous, 25);
        assert_eq!(world.get_block_state_id(&target), stone);
        assert!(start_events.try_recv().is_err());
        assert!(
            client
                .activity
                .inbound_head
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(|pending| pending.movement.as_ref())
                .is_some_and(|prepared| matches!(
                    prepared.continuation,
                    Some(RegionalInputContinuation::ApplyActions(_))
                ))
        );

        client.drain_world_input(&player, None, Some(&world), 1);
        assert_eq!(entity.pos.load().x, f64::from(moved));
        assert_eq!(distance() - previous, 25);
        assert_eq!(world.get_block_state_id(&target), BlockStateId::AIR);
        assert_single_stone_damage(&start_events, &player, target)?;
        assert!(
            client
                .activity
                .inbound_head
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );

        world.entity_tracker.remove_entity(player.as_ref(), &world);
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    fn verify_regional_mining_actions(
        world: &Arc<World>,
        server: &Server,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        use sculith_protocol::bedrock::client::level_event::{CLevelEvent, LevelEvent};

        let terrain = world.level.read_chunk_sync(&chunk, Arc::clone).unwrap();
        let target = BlockPos::new(9, 100, 8);
        let prior = world.get_block_state_id(&target);
        let dirt = Block::DIRT.default_state.id;
        terrain.set_block_absolute_y(9, 100, 8, dirt);
        let loaded = player.has_client_loaded();
        player.set_client_loaded(true);
        let was_grounded = player.get_entity().on_ground.swap(true, Relaxed);
        let send = |action| queue_mining_action(client, player, action, target);
        let mut outgoing = client.outgoing_packet_queue_recv.try_lock().unwrap();
        let receiver = outgoing.as_mut().unwrap();
        while receiver.try_recv().is_ok() {}
        let at = Instant::now() + TICK_PERIOD;
        assert_eq!(player.synced_mining_efficiency_level.load(Relaxed), -1);
        send(PlayerActionType::StartDestroyBlock);
        tick_region(world, chunk, at);
        assert!(player.mining.load(Relaxed));
        assert_eq!(*player.mining_pos.lock().unwrap(), target);
        assert_eq!(player.current_block_destroy_stage.load(Relaxed), 0);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        assert_eq!(
            client.mining_prediction_ticks(server, player, world, target, dirt, 1),
            Some(1)
        );
        tick_region(world, chunk, at + TICK_PERIOD);
        assert_eq!(
            client.mining_prediction_ticks(server, player, world, target, dirt, 1),
            Some(2)
        );
        assert_eq!(player.current_block_destroy_stage.load(Relaxed), 1);
        tick_region(world, chunk, at + TICK_PERIOD);
        assert_eq!(player.current_block_destroy_stage.load(Relaxed), 1);
        let tool_guard = player.hold_bedrock_inventory_edit();
        tick_region(world, chunk, at + TICK_PERIOD * 2);
        assert_eq!(player.current_block_destroy_stage.load(Relaxed), 1);
        drop(tool_guard);
        send(PlayerActionType::AbortDestroyBlock);
        tick_region(world, chunk, at + TICK_PERIOD * 3);
        assert!(!player.mining.load(Relaxed));
        assert_eq!(player.current_block_destroy_stage.load(Relaxed), -1);
        assert_eq!(world.get_block_state_id(&target), dirt);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        assert!(client.activity.mining.lock().unwrap().is_none());
        let events: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok())
            .filter_map(|outgoing| {
                let (id, data) = super::super::split_raw_packet(&outgoing.data)?;
                (i32::from(id) == CLevelEvent::PACKET_ID)
                    .then(|| VarInt::read(&mut data.as_ref()).unwrap().0)
            })
            .collect();
        assert_eq!(
            events,
            [
                LevelEvent::BlockStartBreak as i32,
                LevelEvent::BlockStopBreak as i32
            ]
        );
        drop(outgoing);

        send(PlayerActionType::StartDestroyBlock);
        tick_region(world, chunk, at + TICK_PERIOD * 4);
        assert!(player.mining.load(Relaxed));
        let tool_guard = player.hold_bedrock_inventory_edit();
        send(PlayerActionType::AbortDestroyBlock);
        tick_region(world, chunk, at + TICK_PERIOD * 5);
        assert!(player.mining.load(Relaxed));
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        drop(tool_guard);
        client.drain_world_input(player, None, Some(world), 1);
        assert!(!player.mining.load(Relaxed));
        assert_eq!(world.get_block_state_id(&target), dirt);
        player.get_entity().on_ground.store(was_grounded, Relaxed);
        player.set_client_loaded(loaded);
        terrain.set_block_absolute_y(9, 100, 8, prior);
    }

    fn verify_regional_mining_completion(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        use sculith_data::{BlockStateId, statistic::StatisticCategory};
        use sculith_util::permission::PermissionLvl;

        let target = BlockPos::new(9, 100, 8);
        let terrain = world.level.read_chunk_sync(&chunk, Arc::clone).unwrap();
        let glass = Block::GLASS.default_state.id;
        let prior = terrain.set_block_absolute_y(9, 100, 8, glass);
        let loaded = player.has_client_loaded();
        player.set_client_loaded(true);
        let permission = player.permission_lvl.load();
        player.permission_lvl.store(PermissionLvl::Four);
        let grounded = player.get_entity().on_ground.swap(true, Relaxed);
        let slot = usize::from(player.inventory.get_selected_slot());
        let take_tool = |replacement| {
            let mut inventory = player.inventory.main_inventory.write().unwrap();
            std::mem::replace(inventory.get_mut(slot).unwrap(), replacement)
        };
        let tool = take_tool(ItemStack::EMPTY.clone());
        let mined = || {
            player.stats.lock().unwrap().get(
                StatisticCategory::Mined,
                i32::from(Block::GLASS.id.as_u16()),
            )
        };
        let before = mined();
        let at = Instant::now() + TICK_PERIOD;
        queue_mining_action(client, player, PlayerActionType::StartDestroyBlock, target);
        for tick in 0..8 {
            tick_region(world, chunk, at + TICK_PERIOD * tick);
        }
        assert!(player.mining.load(Relaxed));
        assert_eq!(world.get_block_state_id(&target), glass);
        for tick in 8..12 {
            tick_region(world, chunk, at + TICK_PERIOD * tick);
        }
        assert_eq!(world.get_block_state_id(&target), BlockStateId::AIR);
        assert!(!player.mining.load(Relaxed));
        assert!(client.activity.mining.lock().unwrap().is_none());
        assert_eq!(mined(), before + 1);

        let placed = |state| terrain.set_block_absolute_y(9, 100, 8, state);
        let at = at + TICK_PERIOD * 12;
        placed(glass);
        verify_regional_mining_predictions(world, player, client, at, target);
        placed(glass);
        verify_inline_mining_prediction(world, player, client, at + TICK_PERIOD * 11, target);
        assert_eq!(mined(), before + 3);

        placed(glass);
        queue_mining_action(client, player, PlayerActionType::StartDestroyBlock, target);
        client.drain_world_input(player, None, Some(world), 1);
        assert!(player.mining.load(Relaxed));
        let replacement = Block::STONE.default_state.id;
        placed(replacement);
        let ticks = player.tick_counter.fetch_add(100, Relaxed);
        queue_mining_action(
            client,
            player,
            PlayerActionType::PredictDestroyBlock,
            target,
        );
        client.drain_world_input(player, None, Some(world), 1);
        player.tick_counter.store(ticks, Relaxed);
        assert_eq!(world.get_block_state_id(&target), replacement);
        assert!(!player.mining.load(Relaxed));

        let pickaxe = ItemStack::new(1, &Item::WOODEN_PICKAXE);
        let uid = pickaxe.uid;
        take_tool(pickaxe);
        placed(glass);
        queue_mining_action(client, player, PlayerActionType::StartDestroyBlock, target);
        for tick in 30..42 {
            tick_region(world, chunk, at + TICK_PERIOD * tick);
        }
        assert_eq!(world.get_block_state_id(&target), BlockStateId::AIR);
        assert!(!player.mining.load(Relaxed));
        assert_eq!(mined(), before + 4);
        let worn = player.inventory.held_item();
        assert_eq!(worn.uid, uid);
        assert_eq!(worn.get_damage(), 1);

        take_tool(tool);
        player.get_entity().on_ground.store(grounded, Relaxed);
        player.permission_lvl.store(permission);
        player.set_client_loaded(loaded);
        terrain.set_block_absolute_y(9, 100, 8, prior);
    }

    fn verify_regional_mining_predictions(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &BedrockClient,
        at: Instant,
        target: BlockPos,
    ) {
        use PlayerActionType::{PredictDestroyBlock, StartDestroyBlock, StopDestroyBlock};
        use sculith_data::{BlockState, BlockStateId};
        use sculith_protocol::{
            bedrock::client::{CLevelEvent, CUpdateBlock, level_event::LevelEvent},
            codec::var_uint::VarUInt,
        };

        let chunk = target.chunk_position();
        let glass = Block::GLASS.default_state.id;
        let terrain = world.level.read_chunk_sync(&chunk, Arc::clone).unwrap();
        let put = |state| terrain.set_block_absolute_y(9, 100, 8, state);
        let advance = |tick| tick_region(world, chunk, at + TICK_PERIOD * tick);
        let send = |action, tick| {
            queue_mining_action(client, player, action, target);
            advance(tick);
            assert!(client.activity.inbound_head.lock().unwrap().is_none());
        };
        let mut outgoing = client.outgoing_packet_queue_recv.try_lock().unwrap();
        let receiver = outgoing.as_mut().unwrap();
        while receiver.try_recv().is_ok() {}
        let check_correction =
            |receiver: &mut super::super::PacketReceiver<super::super::OutgoingPacket>,
             state,
             event: LevelEvent| {
                let mut correction = None;
                let mut animation = None;
                while let Ok(packet) = receiver.try_recv() {
                    let (id, data) = super::super::split_raw_packet(&packet.data).unwrap();
                    let mut data = data.as_ref();
                    match i32::from(id) {
                        CUpdateBlock::PACKET_ID => {
                            assert_eq!(BlockPos::read(&mut data).unwrap(), target);
                            correction = Some(VarUInt::read(&mut data).unwrap().0);
                        }
                        CLevelEvent::PACKET_ID => {
                            animation = Some(VarInt::read(&mut data).unwrap().0);
                        }
                        _ => {}
                    }
                }
                assert_eq!(correction, Some(BlockState::to_be_network_id(state)));
                assert_eq!(animation, Some(event as i32));
            };

        send(StartDestroyBlock, 0);
        send(PredictDestroyBlock, 1);
        check_correction(receiver, glass, LevelEvent::BlockUpdateBreak);
        assert!(player.mining.load(Relaxed));
        assert_eq!(world.get_block_state_id(&target), glass);
        for tick in 2..6 {
            advance(tick);
        }
        send(PredictDestroyBlock, 6);
        assert_eq!(world.get_block_state_id(&target), BlockStateId::AIR);
        assert!(!player.mining.load(Relaxed));

        put(glass);
        send(StartDestroyBlock, 7);
        send(StopDestroyBlock, 8);
        check_correction(receiver, glass, LevelEvent::BlockStopBreak);
        assert_eq!(world.get_block_state_id(&target), glass);
        assert!(!player.mining.load(Relaxed));

        send(StartDestroyBlock, 9);
        let replacement = Block::STONE.default_state.id;
        put(replacement);
        send(PredictDestroyBlock, 10);
        check_correction(receiver, replacement, LevelEvent::BlockStopBreak);
        assert_eq!(world.get_block_state_id(&target), replacement);
        assert!(!player.mining.load(Relaxed));
    }

    fn verify_inline_mining_prediction(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &BedrockClient,
        at: Instant,
        target: BlockPos,
    ) {
        let entity = player.get_entity();
        let previous_position = entity.pos.load();
        let wire = player.bedrock_pos().to_f32_lossy();
        entity.set_pos(player.feet_from_bedrock_pos(wire.to_f64()));
        let previous_delta = client.client_delta.load();
        client.client_delta.store(Vector3::new(0.0, -0.08, 0.0));
        let chunk = target.chunk_position();
        queue_mining_action(client, player, PlayerActionType::StartDestroyBlock, target);
        for tick in 0..6 {
            tick_region(world, chunk, at + TICK_PERIOD * tick);
        }
        client.enqueue_play_input(
            player,
            auth_input_packet(
                wire,
                client.input_tick.load(Relaxed) + 1,
                entity.yaw.load(),
                &[InputData::VerticalCollision, InputData::PerformBlockActions],
                None,
                None,
                &[(PlayerActionType::PredictDestroyBlock, target)],
            ),
        );
        tick_region(world, chunk, at + TICK_PERIOD * 6);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        assert!(world.get_block_state_id(&target).to_state().is_air());
        assert!(!player.mining.load(Relaxed));
        client.client_delta.store(previous_delta);
        entity.set_pos(previous_position);
    }

    fn placement_use_data(player: &Player, clicked: BlockPos, reported: &ItemStack) -> Vec<u8> {
        let mut payload = vec![0, 1]; // Click block, triggered by player input.
        clicked.write(&mut payload).unwrap();
        1u8.write(&mut payload).unwrap(); // Up
        VarInt(i32::from(player.inventory.get_selected_slot()))
            .write(&mut payload)
            .unwrap();
        (HandSlot::Mainhand as u8).write(&mut payload).unwrap();
        NetworkItemDescriptor::from(reported)
            .write(&mut payload)
            .unwrap();
        player
            .bedrock_pos()
            .to_f32_lossy()
            .write(&mut payload)
            .unwrap();
        Vector3::new(0.5f32, 1.0, 0.5).write(&mut payload).unwrap();
        VarUInt(sculith_data::BlockState::to_be_network_id(
            Block::STONE.default_state.id,
        ))
        .write(&mut payload)
        .unwrap();
        payload.extend([0, 0]);
        payload
    }

    fn queue_block_placement(
        player: &Arc<Player>,
        client: &BedrockClient,
        clicked: BlockPos,
        reported: &ItemStack,
    ) {
        let mut payload = vec![0, 0, 2, 0];
        payload.extend(placement_use_data(player, clicked, reported));
        client.enqueue_play_input(
            player,
            RawPacket {
                id: SInventoryTransaction::PACKET_ID,
                payload: payload.into(),
            },
        );
    }

    fn verify_regional_block_placement(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        use sculith_data::{BlockStateId, entity::EntityType, statistic::StatisticCategory};
        use sculith_util::permission::PermissionLvl;

        let terrain = world.level.read_chunk_sync(&chunk, Arc::clone).unwrap();
        let targets = [BlockPos::new(10, 100, 8), BlockPos::new(11, 100, 8)];
        let stone = Block::STONE.default_state.id;
        let glass = Block::GLASS.default_state.id;
        let saved = targets.map(|pos| {
            let x = usize::try_from(pos.chunk_relative_position().x).unwrap();
            (
                terrain.set_block_absolute_y(x, 99, 8, stone),
                terrain.set_block_absolute_y(x, 100, 8, BlockStateId::AIR),
            )
        });
        let loaded = player.has_client_loaded();
        player.set_client_loaded(true);
        let permission = player.permission_lvl.load();
        player.permission_lvl.store(PermissionLvl::Four);
        let old_hand = player.inventory.held_item();
        let stack = ItemStack::new(2, &Item::GLASS);
        player.inventory.set_held_item(stack.clone());
        let count = || player.inventory.held_item().item_count;
        let used = || player.get_stat(StatisticCategory::Used, i32::from(Item::GLASS.id));
        let before = used();
        let air = || world.get_block_state_id(&targets[1]) == BlockStateId::AIR;
        let at = Instant::now() + TICK_PERIOD * 32;
        let send = |target: BlockPos, reported: &ItemStack, tick| {
            queue_block_placement(player, client, BlockPos::new(target.0.x, 99, 8), reported);
            tick_region(world, chunk, at + TICK_PERIOD * tick);
        };
        send(targets[0], &stack, 0);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        assert_eq!(world.get_block_state_id(&targets[0]), glass);
        assert_eq!(count(), 1);
        assert_eq!(used(), before + 1);

        send(targets[1], &stack, 1);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        client.drain_world_input(player, None, Some(world), 1);
        assert!(air());
        assert_eq!(count(), 1);
        assert_eq!(used(), before + 1);

        let pig = crate::entity::r#type::from_type(
            &EntityType::PIG,
            Vector3::new(11.5, 100.0, 8.5),
            world,
            uuid::Uuid::new_v4(),
        );
        world.add_entity_silent(pig.clone());
        let held = player.inventory.held_item();
        send(targets[1], &held, 2);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        client.drain_world_input(player, None, Some(world), 1);
        assert!(air());
        assert_eq!(count(), 1);
        world.remove_entity(pig.as_ref());

        let mode = player.gamemode.load();
        player.gamemode.store(GameMode::Creative);
        send(targets[1], &held, 3);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        assert_eq!(world.get_block_state_id(&targets[1]), glass);
        assert_eq!(count(), 1);

        player.gamemode.store(mode);
        player.inventory.set_held_item(old_hand);
        player.permission_lvl.store(permission);
        player.set_client_loaded(loaded);
        for (position, (support, previous)) in targets.into_iter().zip(saved) {
            let x = usize::try_from(position.chunk_relative_position().x).unwrap();
            terrain.set_block_absolute_y(x, 99, 8, support);
            terrain.set_block_absolute_y(x, 100, 8, previous);
        }
    }

    fn verify_chunk_delivery_clock(client: &BedrockClient) {
        assert!(!client.chunk_view_published());
        let previous = client.begin_chunk_view();
        let current = client.begin_chunk_view();
        client.publish_chunk_view(previous);
        assert!(!client.chunk_view_published());
        client.publish_chunk_view(current);
        client.publish_chunk_view(previous);
        assert!(client.chunk_view_published());

        let at = Instant::now();
        let step = TickDeadline {
            at,
            period: TICK_PERIOD,
        };
        assert!(client.claim_chunk_step(Some(step)));
        assert!(!client.claim_chunk_step(Some(step)));
        assert!(client.claim_chunk_step(Some(TickDeadline {
            at: at + TICK_PERIOD,
            ..step
        })));
    }

    fn verify_attack_preparation(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &BedrockClient,
        west: Vector2<i32>,
    ) {
        let target = crate::entity::r#type::from_type(
            &sculith_data::entity::EntityType::PIG,
            Vector3::new(520.0, 100.0, 8.0),
            world,
            uuid::Uuid::new_v4(),
        );
        world.add_entity_silent(target.clone());
        let base = target.get_entity();
        let mut payload = vec![0, 0, 3, 0];
        VarULong(base.entity_id as u64).write(&mut payload).unwrap();
        VarInt(1).write(&mut payload).unwrap();
        VarInt(0).write(&mut payload).unwrap();
        payload.push(0);
        NetworkItemDescriptor::default()
            .write(&mut payload)
            .unwrap();
        payload.extend_from_slice(&[0; 24]);
        let payload: bytes::Bytes = payload.into();
        let advance = |expected| {
            client.enqueue_play_input(
                player,
                RawPacket {
                    id: SInventoryTransaction::PACKET_ID,
                    payload: payload.clone(),
                },
            );
            tick_region(world, west, Instant::now());
            let head = client.activity.inbound_head.lock().unwrap().take().unwrap();
            assert!(std::ptr::eq(head.packet.payload.as_ref(), payload.as_ref()));
            assert_eq!(head.attack.is_some(), expected);
            assert!(client.activity.inbound_queue.is_empty());
        };
        advance(false);
        base.set_pos(Vector3::new(9.0, 100.0, 8.0));
        advance(true);
        world.remove_entity(target.as_ref());
    }

    fn queue_auth_input(
        client: &BedrockClient,
        player: &Arc<Player>,
        position: Vector3<f32>,
        input_tick: u64,
        yaw: f32,
        flags: &[InputData],
    ) {
        client.enqueue_play_input(
            player,
            auth_input_packet(position, input_tick, yaw, flags, None, None, &[]),
        );
    }

    fn auth_input_header(
        position: Vector3<f32>,
        input_tick: u64,
        yaw: f32,
        flags: &[InputData],
        delta: [f32; 3],
    ) -> Vec<u8> {
        use sculith_protocol::bedrock::server::player_auth_input::InputMode;

        let mut payload = Vec::new();
        for value in [0.0, yaw, position.x, position.y, position.z, 0.0, 0.0, yaw] {
            value.write(&mut payload).unwrap();
        }
        VarUInt(u32::try_from(flags.len()).unwrap())
            .write(&mut payload)
            .unwrap();
        for &flag in flags {
            VarInt(flag as i32).write(&mut payload).unwrap();
        }
        for value in [InputMode::Mouse as u32, 0] {
            VarUInt(value).write(&mut payload).unwrap();
        }
        VarInt(0).write(&mut payload).unwrap();
        payload.extend([0; 8]);
        VarULong(input_tick).write(&mut payload).unwrap();
        for value in delta {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        payload
    }

    fn auth_input_packet(
        position: Vector3<f32>,
        input_tick: u64,
        yaw: f32,
        flags: &[InputData],
        item_interaction: Option<&[u8]>,
        request: Option<&[u8]>,
        block_actions: &[(PlayerActionType, BlockPos)],
    ) -> RawPacket {
        let on_ground = flags.contains(&InputData::VerticalCollision);
        let delta = [0.0f32, if on_ground { -0.08 } else { 0.0 }, 0.0];
        let mut payload = auth_input_header(position, input_tick, yaw, flags, delta);
        payload.push(u8::from(item_interaction.is_some()));
        if let Some(interaction) = item_interaction {
            payload.extend_from_slice(interaction);
        }
        payload.push(u8::from(request.is_some()));
        if let Some(request) = request {
            payload.extend_from_slice(request);
        }
        payload.push(u8::from(!block_actions.is_empty()));
        if !block_actions.is_empty() {
            VarUInt(u32::try_from(block_actions.len()).unwrap())
                .write(&mut payload)
                .unwrap();
            for &(action, position) in block_actions {
                VarInt(action as i32).write(&mut payload).unwrap();
                position.write(&mut payload).unwrap();
                VarInt(1).write(&mut payload).unwrap();
            }
        }
        payload.extend([0; 2]);
        payload.extend([0; 28]);
        RawPacket {
            id: SPlayerAuthInput::PACKET_ID,
            payload: payload.into(),
        }
    }

    fn verify_stationary_inputs(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        let entity = player.get_entity();
        let position = player.bedrock_pos().to_f32_lossy();
        entity.set_pos(player.feet_from_bedrock_pos(position.to_f64()));
        entity.on_ground.store(true, Relaxed);
        player.set_client_loaded(true);
        client.client_delta.store(Vector3::new(0.0, -0.08, 0.0));

        let grounded = [InputData::VerticalCollision];
        let enqueue = |tick| queue_auth_input(client, player, position, tick, 0.0, &grounded);
        let start = 200;
        let end = start + REGIONAL_PACKET_BUDGET as u64;
        let at = Instant::now() + TICK_PERIOD * 10;
        for tick in start..=end {
            enqueue(tick);
        }
        tick_region(world, chunk, at);
        assert_eq!(client.input_tick.load(Relaxed), end - 1);
        assert_eq!(client.activity.inbound_queue.len(), 1);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        tick_region(world, chunk, at + TICK_PERIOD);
        assert_eq!(client.input_tick.load(Relaxed), end);
        assert!(client.activity.inbound_queue.is_empty());

        // An otherwise identical landing still needs the world's fall processing.
        player.living_entity.fall_distance.store(1.0);
        enqueue(end + 1);
        enqueue(end + 2);
        tick_region(world, chunk, at + TICK_PERIOD * 2);
        assert_eq!(client.input_tick.load(Relaxed), end);
        assert_eq!(client.activity.inbound_queue.len(), 1);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        assert_eq!(player.living_entity.fall_distance.load(), 1.0);
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(client.input_tick.load(Relaxed), end + 1);
        assert_eq!(player.living_entity.fall_distance.load(), 0.0);
        tick_region(world, chunk, at + TICK_PERIOD * 3);
        assert_eq!(client.input_tick.load(Relaxed), end + 2);
        assert!(client.activity.inbound_queue.is_empty());

        // Flying descent can change the control state without a StartSneaking flag.
        player.abilities.lock().unwrap().flying = true;
        for (offset, held) in [(0, InputData::Descend), (2, InputData::SneakDown)] {
            let tick = end + 3 + u64::from(offset);
            let deadline = at + TICK_PERIOD * (4 + offset);
            queue_auth_input(
                client,
                player,
                position,
                tick,
                0.0,
                &[InputData::VerticalCollision, held],
            );
            tick_region(world, chunk, deadline);
            assert_eq!(client.input_tick.load(Relaxed), tick - 1);
            assert!(!entity.is_sneaking());
            client.drain_world_input(player, None, Some(world), 1);
            assert_eq!(client.input_tick.load(Relaxed), tick);
            assert!(entity.is_sneaking());

            enqueue(tick + 1);
            client.drain_world_input(player, None, Some(world), 1);
            assert!(!entity.is_sneaking());
        }
        player.abilities.lock().unwrap().flying = false;

        let tick = end + 7;
        queue_auth_input(
            client,
            player,
            position,
            tick,
            0.0,
            &[
                InputData::VerticalCollision,
                InputData::Up,
                InputData::JumpDown,
            ],
        );
        tick_region(world, chunk, at + TICK_PERIOD * 8);
        assert_eq!(client.input_tick.load(Relaxed), tick - 1);
        assert!(player.player_input().is_empty());
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(
            player.player_input().bits(),
            (PlayerInput::FORWARD | PlayerInput::JUMP).bits()
        );
        enqueue(tick + 1);
        client.drain_world_input(player, None, Some(world), 1);
        assert!(player.player_input().is_empty());
    }

    fn inline_inventory_swap(
        player: &Player,
        position: Vector3<f32>,
        tick: u64,
        yaw: f32,
        request_id: i32,
    ) -> RawPacket {
        let mut bytes = Vec::new();
        VarInt(request_id).write(&mut bytes).unwrap();
        VarUInt(1).write(&mut bytes).unwrap();
        bytes.extend([2, 2]); // Swap request and its compatibility action ID.
        for slot in [10, 11] {
            let stack = player.inventory.get_slot(usize::from(slot));
            ItemStackRequestSlotInfo {
                container_name: FullContainerName {
                    container_name: ContainerName::CombinedHotBarAndInventory,
                    dynamic_id: None,
                },
                slot_id: slot,
                stack_id: if stack.is_empty() { 0 } else { stack.uid.get() },
            }
            .write(&mut bytes)
            .unwrap();
        }
        VarUInt(0).write(&mut bytes).unwrap();
        0i32.write(&mut bytes).unwrap();
        let flags = [
            InputData::VerticalCollision,
            InputData::PerformItemStackRequest,
        ];
        auth_input_packet(position, tick, yaw, &flags, None, Some(&bytes), &[])
    }

    fn verify_inline_inventory(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        let entity = player.get_entity();
        let position = player.bedrock_pos().to_f32_lossy();
        let inventory = &player.inventory;
        let first = inventory.get_slot(10);
        let second = inventory.get_slot(11);
        inventory.set_slot(10, ItemStack::new(3, &Item::DIAMOND));
        inventory.set_slot(11, ItemStack::EMPTY.clone());
        let counts = || {
            [
                inventory.get_slot(10).item_count,
                inventory.get_slot(11).item_count,
            ]
        };
        let enqueue = |tick, yaw, request_id| {
            client.enqueue_play_input(
                player,
                inline_inventory_swap(player, position, tick, yaw, request_id),
            );
        };

        let at = Instant::now() + TICK_PERIOD * 20;
        enqueue(300, 0.0, -31);
        tick_region(world, chunk, at);
        assert_eq!(counts(), [0, 3]);
        assert_eq!(client.input_tick.load(Relaxed), 300);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        enqueue(301, 15.0, -32);
        tick_region(world, chunk, at + TICK_PERIOD);
        assert_eq!(counts(), [0, 3]);
        assert_eq!(client.input_tick.load(Relaxed), 300);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(counts(), [3, 0]);
        assert_eq!(client.input_tick.load(Relaxed), 301);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        inventory.set_slot(10, first);
        inventory.set_slot(11, second);
        entity.set_rotation(0.0, 0.0);
    }

    fn verify_stationary_turns(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        let entity = player.get_entity();
        let position = player.bedrock_pos().to_f32_lossy();
        let start = client.input_tick.load(Relaxed) + 1;
        let enqueue = |tick, yaw| {
            queue_auth_input(
                client,
                player,
                position,
                tick,
                yaw,
                &[InputData::VerticalCollision],
            );
        };
        let at = Instant::now() + TICK_PERIOD * 20;
        enqueue(start, 22.5);
        enqueue(start + 1, 45.0);
        tick_region(world, chunk, at);
        assert_eq!(entity.yaw.load(), 22.5);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());

        // Without a tracking entry, finishing delivery still needs the world.
        client.drain_world_input(player, None, Some(world), 1);
        world
            .entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), world);
        tick_region(world, chunk, at + TICK_PERIOD);
        assert_eq!(entity.yaw.load(), 45.0);
        assert_eq!(client.input_tick.load(Relaxed), start + 1);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        player.living_entity.fall_distance.store(1.0);
        enqueue(start + 2, 67.5);
        enqueue(start + 3, 90.0);
        tick_region(world, chunk, at + TICK_PERIOD * 2);
        assert_eq!(entity.yaw.load(), 67.5);
        assert_eq!(player.living_entity.fall_distance.load(), 1.0);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(player.living_entity.fall_distance.load(), 0.0);
        tick_region(world, chunk, at + TICK_PERIOD * 3);
        assert_eq!(entity.yaw.load(), 90.0);
        assert_eq!(client.input_tick.load(Relaxed), start + 3);
        assert!(client.activity.inbound_queue.is_empty());
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        world.entity_tracker.remove_entity(player.as_ref(), world);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn walking_teleport_ack_consumes_one_bounded_step_on_both_paths() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        for (regional, vertical) in [(false, -0.08), (true, -0.08), (false, 0.1), (true, 0.1)] {
            let target = Vector3::new(70.0, 100.0, -12.0);
            player.request_teleport(target, 0.0, 0.0);
            player.set_client_loaded(false);
            let sent = client.teleport_sent_pos.load();
            let walking = [
                InputData::VerticalCollision,
                InputData::Up,
                InputData::HandledTeleport,
            ];
            let submit =
                |offset: f32, y: f32, step: f32, flags: &[InputData]| -> std::io::Result<()> {
                    let mut payload = auth_input_header(
                        sent.add_raw(offset, y, 0.0),
                        9,
                        0.0,
                        flags,
                        [step, vertical, 0.0],
                    );
                    // No interactions, item request or block actions. Zero analogue and look vectors.
                    payload.extend([0; 33]);
                    if regional {
                        assert!(client.try_regional_teleport_input(&player, &payload, || true));
                    } else {
                        let packet = SPlayerAuthInput::read(&mut payload.as_slice())
                            .map_err(std::io::Error::other)?;
                        assert!(client.await_teleport(&player, &packet));
                    }
                    Ok(())
                };
            for (offset, step, handled) in [
                (0.2158, 0.2158, false),
                (0.2158, 0.0, true),
                (1.25, 1.25, true),
                (0.2158, f32::NAN, true),
                (f32::INFINITY, 0.0, true),
            ] {
                submit(
                    offset,
                    0.0,
                    step,
                    if handled { &walking } else { &walking[..2] },
                )?;
                assert!(!player.has_client_loaded());
                assert!(client.activity.sent_teleport_id.load().is_some());
            }
            if vertical > 0.0 {
                submit(0.2158, 0.0, 0.2158, &walking[1..])?;
                assert!(!player.has_client_loaded());
                submit(0.2158, -0.02, 0.2158, &walking)?;
                assert!(!player.has_client_loaded());
            }
            submit(0.2158, 0.0, 0.2158, &walking)?;
            assert!(player.has_client_loaded());
            assert!(client.activity.sent_teleport_id.load().is_none());
            assert!(
                player
                    .awaiting_teleport
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_none()
            );
            assert_eq!(player.position(), target);
        }
        client.close().await;
        world.level.shutdown().await;
        server.stop();
        Ok(())
    }

    fn verify_teleport_acknowledgement(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        let enqueue = |position| queue_auth_input(client, player, position, 7, 0.0, &[]);
        let advance = || tick_region(world, chunk, Instant::now());
        let previous_input = client.input_tick.load(Relaxed);

        enqueue(player.bedrock_pos().to_f32_lossy());
        advance();
        assert!(client.activity.inbound_head.lock().unwrap().is_some());

        let mut destination = player.position();
        destination.x += 1.0;
        player.request_teleport(destination, 0.0, 0.0);
        player.set_client_loaded(false);
        enqueue(client.teleport_sent_pos.load());
        advance();
        assert!(player.awaiting_teleport.lock().unwrap().is_none());
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        assert_eq!(client.teleport_unconfirmed_inputs.load(Relaxed), 1);
        assert_eq!(client.input_tick.load(Relaxed), previous_input);
        assert_eq!(player.get_entity().pos.load(), destination);
        assert!(player.has_client_loaded());

        player.request_teleport(Vector3::new(10.0, 100.0, 8.0), 0.0, 0.0);
        let sent_id = client.activity.sent_teleport_id.load().unwrap();
        // Start a newer teleport before its packet has been queued.
        let next_id = sent_id.wrapping_add(1);
        let next = (VarInt(next_id), destination);
        *player.awaiting_teleport.lock().unwrap() = Some(next);
        player.set_client_loaded(false);
        enqueue(client.teleport_sent_pos.load());
        advance();
        assert_eq!(*player.awaiting_teleport.lock().unwrap(), Some(next));
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        client.drain_world_input(player, None, Some(world), 1);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        assert_eq!(*player.awaiting_teleport.lock().unwrap(), Some(next));
        assert!(!player.has_client_loaded());

        client.send_teleport(player);
        assert_eq!(client.activity.sent_teleport_id.load(), Some(sent_id));
        player.get_entity().set_pos(destination);
        client.send_teleport(player);
        assert_eq!(client.activity.sent_teleport_id.load(), Some(next_id));
        enqueue(client.teleport_sent_pos.load());
        advance();
        assert!(player.awaiting_teleport.lock().unwrap().is_none());
        assert!(player.has_client_loaded());
    }

    fn verify_superseded_teleport(
        world: &Arc<World>,
        server: &Arc<Server>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
    ) {
        let old = Vector3::new(1034.0, 100.0, 8.0);
        let latest = Vector3::new(1036.0, 100.0, 8.0);
        let (entered, parked) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        server.plugin_manager.register(
            Arc::new(TeleportPacketObserver {
                delayed_x: 1034.0,
                entered,
                release: Mutex::new(release),
            }),
            EventPriority::Normal,
            true,
        );
        let mut outgoing = client.outgoing_packet_queue_recv.try_lock().unwrap();
        let outgoing = outgoing.as_mut().unwrap();
        while outgoing.try_recv().is_ok() {}
        std::thread::scope(|scope| {
            let older = scope.spawn(|| player.request_teleport(old, 0.0, 0.0));
            parked.recv_timeout(Duration::from_secs(10)).unwrap();
            let newer = scope.spawn(|| player.request_teleport(latest, 0.0, 0.0));
            newer.join().unwrap();
            resume.send(()).unwrap();
            older.join().unwrap();
        });

        let sent: Vec<_> = std::iter::from_fn(|| outgoing.try_recv().ok())
            .filter_map(|outgoing| {
                let (id, payload) = super::super::split_raw_packet(&outgoing.data)?;
                (i32::from(id) == CMovePlayer::PACKET_ID)
                    .then(|| CMovePlayer::read(&mut payload.as_ref()).unwrap().position)
            })
            .collect();
        assert_eq!(player.position(), latest);
        let wire = player.bedrock_pos().to_f32_lossy().add_raw(0.25, 0.0, 0.0);
        assert_eq!(sent, [wire]);

        player.set_client_loaded(false);
        queue_auth_input(client, player, wire, 8, 0.0, &[InputData::HandledTeleport]);
        client.drain_world_input(player, None, Some(world), 1);
        assert!(player.awaiting_teleport.lock().unwrap().is_none());
        assert!(player.has_client_loaded());
    }

    fn seed_walk_floor(world: &Arc<World>, xs: std::ops::RangeInclusive<i32>) {
        for x in xs {
            for z in 7..=9 {
                world.set_block_state(
                    &BlockPos::new(x, 99, z),
                    Block::STONE.default_state.id,
                    BlockFlags::FORCE_STATE,
                );
            }
        }
    }

    #[tokio::test]
    async fn level_walk_uses_loaded_support_on_both_paths() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::world::chunker;

        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        let chunk = seed_mining_input_region(&world, &player);
        seed_walk_floor(&world, 7..=9);
        let entity = player.get_entity();
        let origin = player.bedrock_pos().to_f32_lossy();
        entity.set_pos(player.feet_from_bedrock_pos(origin.to_f64()));
        entity.on_ground.store(false, Relaxed);
        world
            .entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), &world);
        chunker::update_position(&player);

        let step = |tick, x, y, flags: &[InputData], end_y: f32| {
            let mut payload = auth_input_header(
                Vector3::new(x, y, origin.z),
                tick,
                entity.yaw.load(),
                flags,
                [0.125, end_y, 0.0],
            );
            // No item action, stack request, block actions or vehicle. The
            // trailing control and camera vectors are all zero.
            payload.extend([0; 33]);
            client.enqueue_play_input(
                &player,
                RawPacket {
                    id: SPlayerAuthInput::PACKET_ID,
                    payload: payload.into(),
                },
            );
        };
        let walking = [InputData::Up, InputData::VerticalCollision];
        let start = client.input_tick.load(Relaxed) + 1;
        step(start, 8.375, origin.y, &walking, 0.0);
        client.drain_world_input(&player, None, Some(&world), 1);
        assert_eq!(entity.pos.load().x, 8.375);
        assert!(entity.on_ground.load(Relaxed));

        // The first gravity update after a level input still has solid support.
        step(start + 1, 8.4375, origin.y, &walking, -0.08);
        tick_region(&world, chunk, Instant::now() + TICK_PERIOD * 29);
        assert_eq!(entity.pos.load().x, 8.4375);
        assert!(entity.on_ground.load(Relaxed));
        assert!(!client.has_waiting_input());

        step(start + 2, 8.5, origin.y, &walking, 0.0);
        tick_region(&world, chunk, Instant::now() + TICK_PERIOD * 30);
        assert_eq!(entity.pos.load().x, 8.5);
        assert_eq!(client.input_tick.load(Relaxed), start + 2);
        assert!(!client.has_waiting_input());
        assert!(entity.on_ground.load(Relaxed));

        step(start + 3, 8.625, origin.y, &[InputData::Up], 0.0);
        client.drain_world_input(&player, None, Some(&world), 1);
        assert!(entity.on_ground.load(Relaxed));

        step(start + 4, 8.5, origin.y, &walking, 0.1);
        client.drain_world_input(&player, None, Some(&world), 1);
        assert_eq!(entity.pos.load().x, 8.5);
        assert!(entity.on_ground.load(Relaxed));

        step(start + 5, 8.625, origin.y, &walking, 0.1);
        tick_region(&world, chunk, Instant::now() + TICK_PERIOD * 31);
        assert_eq!(entity.pos.load().x, 8.625);
        assert!(entity.on_ground.load(Relaxed));
        assert!(!client.has_waiting_input());

        step(
            start + 6,
            8.5,
            origin.y,
            &[InputData::VerticalCollision, InputData::StartJumping],
            0.1,
        );
        client.drain_world_input(&player, None, Some(&world), 1);
        assert!(!entity.on_ground.load(Relaxed));

        world.set_block_state(
            &BlockPos::new(8, 99, 8),
            Block::AIR.default_state.id,
            BlockFlags::FORCE_STATE,
        );
        step(start + 7, 8.375, origin.y, &walking, 0.1);
        client.drain_world_input(&player, None, Some(&world), 1);
        assert_eq!(client.input_tick.load(Relaxed), start + 7);
        assert!(!entity.on_ground.load(Relaxed));

        seed_walk_floor(&world, 8..=8);
        step(start + 8, 8.5, origin.y + 0.125, &walking, 0.0);
        client.drain_world_input(&player, None, Some(&world), 1);
        assert!(!entity.on_ground.load(Relaxed));
        assert_eq!(client.input_tick.load(Relaxed), start + 8);

        world.players.store(Arc::default());
        client.close().await;
        drop(server);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn latency_reply_does_not_delay_the_next_walk_or_expand_its_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        seed_mining_input_region(&world, &player);
        seed_walk_floor(&world, 7..=9);
        let entity = player.get_entity();
        let origin = player.bedrock_pos().to_f32_lossy();
        entity.set_pos(player.feet_from_bedrock_pos(origin.to_f64()));
        client.client_delta.store(Vector3::new(0.0, -0.08, 0.0));
        let reply = || -> Result<(), Box<dyn std::error::Error>> {
            let timestamp = client.next_latency_id.load(Relaxed);
            client.send_latency_probe();
            let mut payload = Vec::new();
            NetworkStackLatency {
                timestamp,
                from_server: true,
            }
            .write(&mut payload)?;
            client.enqueue_play_input(
                &player,
                RawPacket {
                    id: NetworkStackLatency::PACKET_ID,
                    payload: payload.into(),
                },
            );
            Ok(())
        };
        let step = |x, tick| {
            queue_auth_input(
                &client,
                &player,
                Vector3::new(x, origin.y, origin.z),
                tick,
                0.0,
                &[InputData::VerticalCollision, InputData::Up],
            );
        };
        let service =
            || world.process_waiting_steps(&server, Instant::now() + Duration::from_secs(1));

        player.ping.store(0, Relaxed);
        reply()?;
        step(8.5, 1);
        step(8.75, 2);
        service();
        assert!(player.ping.load(Relaxed) > 0);
        assert_eq!(client.input_tick.load(Relaxed), 1);
        assert_eq!(entity.pos.load().x, 8.5);
        client.drain_world_input(&player, None, Some(&world), 2);
        assert_eq!(client.input_tick.load(Relaxed), 1);
        client.drain_world_input(&player, None, Some(&world), 1);
        assert_eq!(client.input_tick.load(Relaxed), 2);

        reply()?;
        reply()?;
        step(8.875, 3);
        service();
        service();
        assert_eq!(client.input_tick.load(Relaxed), 2);
        assert!(client.has_waiting_input());
        client.drain_world_input(&player, None, Some(&world), 3);
        assert_eq!(client.input_tick.load(Relaxed), 3);
        assert!(!client.has_waiting_input());
        Ok(())
    }

    #[tokio::test]
    async fn waiting_walks_keep_the_input_order_and_apply_each_step_once()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::player::statistics::CustomStatistic;
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        let chunk = seed_mining_input_region(&world, &player);
        seed_walk_floor(&world, 7..=9);
        let entity = player.get_entity();
        let origin = player.bedrock_pos().to_f32_lossy();
        entity.set_pos(player.feet_from_bedrock_pos(origin.to_f64()));
        entity.next_step.store(2.0);
        // Simulate the previous grounded input. A fresh connection still needs
        // the regular movement path to establish its vertical delta.
        client.client_delta.store(Vector3::new(0.0, -0.08, 0.0));
        world
            .entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), &world);
        crate::world::chunker::update_position(&player);

        let step = |x, tick, flag| {
            queue_auth_input(
                &client,
                &player,
                Vector3::new(x, origin.y, origin.z),
                tick,
                0.0,
                &[InputData::VerticalCollision, flag],
            );
        };
        let service =
            || world.process_waiting_steps(&server, Instant::now() + Duration::from_secs(1));
        let finish = || client.drain_world_input(&player, None, Some(&world), 8);
        let distance = || player.get_custom_stat(CustomStatistic::WalkOneCm);

        world.movement_wake.acknowledge();
        step(8.5, 1, InputData::Right);
        step(8.75, 2, InputData::Up);
        assert!(world.movement_wake.pending_on_ticker());
        world.process_waiting_steps(&server, Instant::now());
        assert_eq!(entity.pos.load().x, 8.25);
        service();
        assert_eq!(entity.pos.load().x, 8.5);
        assert_eq!(client.input_tick.load(Relaxed), 1);
        assert!(client.has_waiting_input());
        service();
        assert_eq!(entity.pos.load().x, 8.5);
        client.drain_world_input(&player, None, Some(&world), 1);
        assert_eq!(entity.pos.load().x, 8.5);
        assert!(client.has_waiting_input());
        finish();
        assert_eq!(entity.pos.load().x, 8.75);
        assert_eq!(distance(), 50);
        tick_region(&world, chunk, Instant::now());
        finish();
        assert_eq!(distance(), 50);

        // Losing the floor under a level step requires the world path. A
        // collision flag alone cannot establish a landing on the missing block.
        world.set_block_state(
            &BlockPos::new(8, 99, 8),
            Block::AIR.default_state.id,
            BlockFlags::FORCE_STATE,
        );
        client.client_delta.store(Vector3::default());
        step(8.875, 3, InputData::Left);
        // A region may dequeue and decode the input just before the world
        // claims its spare time. The pending head is still a valid input.
        tick_region(&world, chunk, Instant::now() + TICK_PERIOD * 2);
        assert_eq!(entity.pos.load().x, 8.75);
        assert!(client.activity.inbound_queue.is_empty());
        assert!(client.has_waiting_input());
        service();
        assert_eq!(entity.pos.load().x, 8.875);
        assert!(!entity.on_ground.load(Relaxed));
        assert_eq!(client.input_tick.load(Relaxed), 3);
        finish();

        // An action at the front blocks the following step until normal input
        // handling. A world cutover must invalidate both queued packets.
        step(9.0, 4, InputData::StartSprinting);
        step(9.125, 5, InputData::Left);
        service();
        service();
        assert_eq!(entity.pos.load().x, 8.875);
        assert_eq!(client.input_tick.load(Relaxed), 3);
        assert!(client.has_waiting_input());
        client.begin_world_input_epoch();
        finish();
        assert_eq!(entity.pos.load().x, 8.875);
        assert!(!client.has_waiting_input());

        step(16.5, 6, InputData::Right);
        service();
        assert_eq!(entity.pos.load().x, 8.875);
        assert_eq!(client.input_tick.load(Relaxed), 3);
        world.players.store(Arc::default());
        Ok(())
    }

    #[tokio::test]
    async fn waiting_walk_hands_off_to_another_region_without_relocking_the_player()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::world::RegionLayout;

        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        let west = seed_mining_input_region(&world, &player);
        let east = Vector2::new(1, 0);
        world
            .level
            .loaded_chunks
            .insert(east, sculith_world::chunk::ChunkData::empty_sync(1, 0));
        seed_walk_floor(&world, 15..=16);
        let entity = player.get_entity();
        entity.set_pos(Vector3::new(15.875, 100.0, 8.5));
        let at = player.bedrock_pos().to_f32_lossy();
        entity.set_pos(player.feet_from_bedrock_pos(at.to_f64()));
        world
            .entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), &world);
        // Both columns are loaded. A step between owners must fall back to
        // normal movement, which claims the connection for the handoff.
        let first: RegionChunks = Arc::from([west]);
        let second: RegionChunks = Arc::from([east]);
        world
            .region_layout
            .store(Arc::new(RegionLayout::from_active(
                [(west, 1), (east, 2)].into_iter().collect(),
                [(1, first), (2, second)].into_iter().collect(),
            )));
        queue_auth_input(
            &client,
            &player,
            Vector3::new(16.125, at.y, at.z),
            1,
            0.0,
            &[InputData::VerticalCollision, InputData::Right],
        );
        let busy = client
            .regional_work()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        world.process_waiting_steps(&server, Instant::now() + Duration::from_secs(1));
        assert_eq!(entity.chunk_pos.load(), west);
        assert!(client.has_waiting_input());
        drop(busy);

        // Keep the test bounded even if a regression stalls the movement worker.
        let (finished, result) = mpsc::channel();
        let moving = world.clone();
        let runtime = tokio::runtime::Handle::current();
        let worker = std::thread::spawn(move || {
            let _runtime = runtime.enter();
            moving.process_waiting_steps(&server, Instant::now() + Duration::from_secs(1));
            let _ = finished.send(());
        });
        result.recv_timeout(Duration::from_secs(5))?;
        worker.join().map_err(|_| "waiting walk worker failed")?;
        assert_eq!(entity.chunk_pos.load(), east);
        assert_eq!(entity.pos.load().x, 16.125);
        assert_eq!(client.input_tick.load(Relaxed), 1);
        assert!(!client.has_waiting_input());
        assert!(client.regional_work().try_lock().is_ok());
        world.players.store(Arc::default());
        Ok(())
    }

    #[tokio::test]
    async fn accepted_crossing_dispatches_the_new_circle_in_the_same_region_step()
    -> std::io::Result<()> {
        use crate::world::chunker;
        use sculith_world::chunk::ChunkData;
        use std::sync::PoisonError;

        let directory = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&directory).await;
        let origin = seed_mining_input_region(&world, &player);
        let destination = origin.add_raw(1, 0);
        for x in -2..=3 {
            for z in -2..=2 {
                world
                    .level
                    .loaded_chunks
                    .entry(Vector2::new(x, z))
                    .or_insert_with(|| ChunkData::empty_sync(x, z));
            }
        }
        world
            .forced_chunks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(destination);
        world.update_active_chunks();
        world.tick_chunks();
        // Activation offers every work flag, including terrain, before the first input.
        tick_region(&world, origin, Instant::now());
        seed_walk_floor(&world, 14..=17);
        let entity = player.get_entity();
        entity.set_pos(Vector3::new(15.875, 100.0, 8.0));
        let position = player.bedrock_pos().to_f32_lossy();
        entity.set_pos(player.feet_from_bedrock_pos(position.to_f64()));
        entity.next_step.store(10.0);
        let mut config = (*player.config.load_full()).clone();
        config.view_distance = std::num::NonZeroU8::MIN.saturating_add(1);
        player.config.store(Arc::new(config));
        player.bedrock_spawned.store(true, Relaxed);
        client.set_player(player.clone());
        world
            .entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), &world);
        chunker::update_position(&player);

        let sender = || {
            player
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        let mark_visible = |skip| {
            let view = player.watched_section.load();
            let mut chunks = sender();
            for pos in view.all_chunks_within() {
                if Some(pos) != skip && chunker::bedrock_column_in_view(view, pos) {
                    chunks.mark_sent_out_of_band(pos);
                }
            }
        };
        let cross = |tick| {
            queue_auth_input(
                &client,
                &player,
                Vector3::new(16.125, position.y, position.z),
                tick,
                entity.yaw.load(),
                &[InputData::VerticalCollision],
            );
        };
        let start = Instant::now() + TICK_PERIOD;
        // Discarding an old-world input must not dispatch the waiting origin column.
        mark_visible(Some(origin));
        cross(1);
        client.begin_world_input_epoch();
        tick_region(&world, origin, start);
        assert_eq!(player.watched_section.load().center, origin);
        assert!(!sender().is_chunk_sent(&origin));
        assert_eq!(client.activity.last_chunk_step.load(), None);

        sender().mark_sent_out_of_band(origin);
        let at = start + TICK_PERIOD;
        cross(2);
        tick_region(&world, origin, at);
        assert_eq!(player.watched_section.load().center, destination);
        assert_eq!(client.activity.last_chunk_step.load(), Some(at));
        assert_eq!(sender().sent_chunks_count(), 13);
        let frontier = destination.add_raw(2, 0);
        assert!(sender().is_chunk_sent(&frontier));

        // A separate terrain offer survives the same deadline without a second dispatch.
        mark_visible(None);
        assert!(sender().retire_chunk(frontier));
        sender().enqueue_chunk(frontier);
        assert!(world.offer_regional_terrain(client.id, &player));
        tick_region(&world, destination, at);
        assert!(!sender().is_chunk_sent(&frontier));
        tick_region(&world, destination, at + TICK_PERIOD);
        assert!(sender().is_chunk_sent(&frontier));

        world.entity_tracker.remove_entity(player.as_ref(), &world);
        world.players.store(Arc::default());
        client.clear_player();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn waiting_walk_can_cross_a_loaded_boundary_but_cannot_load_terrain()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        let origin = seed_mining_input_region(&world, &player);
        let entity = player.get_entity();
        entity.set_pos(Vector3::new(15.875, 100.0, 8.5));
        let at = player.bedrock_pos().to_f32_lossy();
        entity.set_pos(player.feet_from_bedrock_pos(at.to_f64()));
        world
            .entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), &world);
        let east = Vector2::new(1, 0);
        world.level.loaded_chunks.remove(&east);
        let step = |tick| {
            queue_auth_input(
                &client,
                &player,
                Vector3::new(16.125, at.y, at.z),
                tick,
                0.0,
                &[InputData::VerticalCollision, InputData::Right],
            );
            world.process_waiting_steps(&server, Instant::now() + Duration::from_secs(1));
        };
        step(1);
        assert_eq!(entity.pos.load().x, 15.875);
        assert!(!world.level.is_chunk_loaded(&east));
        client.begin_world_input_epoch();
        client.drain_world_input(&player, None, Some(&world), 8);
        world
            .level
            .loaded_chunks
            .insert(east, sculith_world::chunk::ChunkData::empty_sync(1, 0));
        world
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(east);
        world.update_active_chunks();
        world.tick_chunks();
        assert_eq!(
            world.region_layout.load().owner(origin),
            world.region_layout.load().owner(east)
        );
        // Drain any activation offers before enabling terrain for this client.
        let first = Instant::now() + TICK_PERIOD;
        tick_region(&world, origin, first);
        seed_walk_floor(&world, 15..=16);
        let frontier = east.add_raw(2, 0);
        world
            .level
            .loaded_chunks
            .entry(frontier)
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(frontier.x, frontier.y));
        let mut config = (*player.config.load_full()).clone();
        config.view_distance = std::num::NonZeroU8::MIN.saturating_add(1);
        player.config.store(Arc::new(config));
        player.bedrock_spawned.store(true, Relaxed);
        client.set_player(player.clone());
        crate::world::chunker::update_position(&player);
        let sender = || {
            player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let previous = player.watched_section.load();
        assert_eq!(previous.center, origin);
        for pos in previous.all_chunks_within() {
            if crate::world::chunker::bedrock_column_in_view(previous, pos) {
                sender().mark_sent_out_of_band(pos);
            }
        }
        assert_eq!(sender().sent_chunks_count(), 13);
        step(2);
        assert_eq!(entity.pos.load().x, 16.125);
        assert_eq!(entity.chunk_pos.load(), east);
        assert_eq!(client.input_tick.load(Relaxed), 2);
        assert!(!client.has_waiting_input());
        assert_eq!(player.watched_section.load().center, east);
        assert!(!sender().is_chunk_sent(&frontier));
        assert_eq!(client.activity.last_chunk_step.load(), None);
        // No world tick intervenes. Only the next regional deadline may dispatch.
        let next = first + TICK_PERIOD;
        tick_region(&world, east, next);
        assert_eq!(client.activity.last_chunk_step.load(), Some(next));
        assert!(sender().is_chunk_sent(&frontier));
        world.entity_tracker.remove_entity(player.as_ref(), &world);
        world.players.store(Arc::default());
        client.clear_player();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    fn verify_grounded_walks(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        use crate::entity::player::statistics::CustomStatistic;
        use crate::world::chunker;

        let entity = player.get_entity();
        let position = player.bedrock_pos().to_f32_lossy();
        seed_walk_floor(world, 7..=9);
        world.set_block_state(
            &BlockPos::new(9, 100, 8),
            Block::AIR.default_state.id,
            BlockFlags::FORCE_STATE,
        );
        entity.set_pos(player.feet_from_bedrock_pos(position.to_f64()));
        world
            .entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), world);
        chunker::update_position(player);

        let walk = |x, tick, direction: Option<InputData>| {
            let mut flags = vec![InputData::VerticalCollision];
            flags.extend(direction);
            queue_auth_input(
                client,
                player,
                Vector3::new(x, position.y, position.z),
                tick,
                entity.yaw.load(),
                &flags,
            );
        };
        let distance = || player.get_custom_stat(CustomStatistic::WalkOneCm);
        let at = Instant::now() + TICK_PERIOD * 30;
        let start = client.input_tick.load(Relaxed) + 1;
        walk(8.25, start, Some(InputData::Up));
        walk(8.5, start + 1, Some(InputData::Left));
        tick_region(world, chunk, at);
        assert_eq!(entity.pos.load().x, 8.5);
        assert_eq!(player.player_input().bits(), PlayerInput::LEFT.bits());
        assert_eq!(distance(), 50);
        assert_eq!(entity.movement.load(), Vector3::new(0.25, 0.0, 0.0));
        assert_eq!(entity.move_dist.load(), 0.30);
        assert_eq!(entity.fly_dist.load(), 0.30);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        // A step crossing the sound threshold applies its effects once through the world.
        entity.next_step.store(0.38);
        walk(8.75, start + 2, Some(InputData::Right));
        walk(8.875, start + 3, None);
        tick_region(world, chunk, at + TICK_PERIOD);
        assert_eq!(entity.pos.load().x, 8.75);
        assert_eq!(player.player_input().bits(), PlayerInput::RIGHT.bits());
        assert_eq!(distance(), 50);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(distance(), 75);
        assert_eq!(player.player_input().bits(), PlayerInput::RIGHT.bits());
        assert!(entity.next_step.load() > 0.38);
        tick_region(world, chunk, at + TICK_PERIOD * 2);
        assert_eq!(entity.pos.load().x, 8.875);
        assert_eq!(distance(), 87);
        assert!(player.player_input().is_empty());
        assert!(client.activity.inbound_queue.is_empty());
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        verify_grounded_sprints(world, player, client, chunk);
        verify_walking_inventory(world, player, client, chunk);
        verify_inline_mining_after_movement(world, player, client, chunk);
        verify_inline_placement_after_movement(world, player, client, chunk);
        world.entity_tracker.remove_entity(player.as_ref(), world);
    }

    fn inline_placement_input(
        player: &Player,
        clicked: BlockPos,
        position: Vector3<f32>,
        tick: u64,
    ) -> RawPacket {
        let mut use_item = vec![0, 0, 0]; // No legacy request, legacy slots or actions.
        use_item.extend(placement_use_data(
            player,
            clicked,
            &player.inventory.held_item(),
        ));
        auth_input_packet(
            position,
            tick,
            player.get_entity().yaw.load(),
            &[
                InputData::VerticalCollision,
                InputData::PerformItemInteraction,
            ],
            Some(&use_item),
            None,
            &[],
        )
    }

    fn verify_inline_placement_after_movement(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        use crate::entity::player::statistics::CustomStatistic;
        use sculith_data::{BlockStateId, statistic::StatisticCategory};
        use sculith_util::permission::PermissionLvl;

        let entity = player.get_entity();
        let previous = entity.pos.load();
        let position = Vector3::new(8.0, player.bedrock_pos().y as f32, 8.0);
        entity.set_pos(player.feet_from_bedrock_pos(position.to_f64()));
        let step = entity.next_step.swap(100.0);
        let permission = player.permission_lvl.load();
        player.permission_lvl.store(PermissionLvl::Four);
        let old_item = player.inventory.held_item();
        player
            .inventory
            .set_held_item(ItemStack::new(3, &Item::GLASS));
        let terrain = world.level.read_chunk_sync(&chunk, Arc::clone).unwrap();
        let put = |position: BlockPos, state| {
            let relative = position.chunk_relative_position();
            terrain.set_block_absolute_y(
                usize::try_from(relative.x).unwrap(),
                position.0.y,
                usize::try_from(relative.z).unwrap(),
                state,
            )
        };
        let clicks = [8, 9, 10].map(|z| BlockPos::new(14, 99, z));
        let above = |position: BlockPos| BlockPos::new(position.0.x, 100, position.0.z);
        let original = clicks.map(|pos| {
            (
                put(pos, Block::STONE.default_state.id),
                put(above(pos), BlockStateId::AIR),
            )
        });
        let state = |index: usize| world.get_block_state_id(&above(clicks[index]));
        let glass = Block::GLASS.default_state.id;
        let at = Instant::now() + TICK_PERIOD * 60;
        let tick = client.input_tick.load(Relaxed) + 1;
        let queue = |index: usize, x| {
            let wire = Vector3::new(x, position.y, position.z);
            let packet = inline_placement_input(player, clicks[index], wire, tick + index as u64);
            client.enqueue_play_input(player, packet);
            tick_region(world, chunk, at + TICK_PERIOD * index as u32);
        };
        let distance = || player.get_custom_stat(CustomStatistic::WalkOneCm);
        let used = || player.get_stat(StatisticCategory::Used, i32::from(Item::GLASS.id));
        let (before_used, before_walk) = (used(), distance());
        let totals = || {
            (
                player.inventory.held_item().item_count,
                used() - before_used,
                distance() - before_walk,
            )
        };

        assert!(!player.can_interact_with_block_at(&clicks[0], 1.0));
        queue(0, 8.75);
        assert_eq!(entity.pos.load().x, 8.75);
        assert_eq!(state(0), glass);
        assert_eq!(totals(), (2, 1, 75));
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        let edit = player.hold_bedrock_inventory_edit();
        queue(1, 9.0);
        assert_eq!(entity.pos.load().x, 9.0);
        assert_eq!(state(1), BlockStateId::AIR);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        drop(edit);
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(state(1), glass);
        assert_eq!(totals(), (1, 2, 100));

        let edit = player.hold_bedrock_inventory_edit();
        queue(2, 9.125);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        drop(edit);
        let changed = entity.pos.load().add_raw(0.0, 0.0, 0.25);
        entity.set_pos(changed);
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(entity.pos.load(), changed);
        assert_eq!(state(2), BlockStateId::AIR);
        assert_eq!(totals(), (1, 2, 112));
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        for (pos, (support, target)) in clicks.into_iter().zip(original) {
            put(pos, support);
            put(above(pos), target);
        }
        player.permission_lvl.store(permission);
        player.inventory.set_held_item(old_item);
        entity.next_step.store(step);
        entity.set_pos(previous);
    }

    fn verify_inline_mining_after_movement(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        use crate::entity::player::statistics::CustomStatistic;
        use PlayerActionType::{AbortDestroyBlock, StartDestroyBlock};

        let entity = player.get_entity();
        let wire = player.bedrock_pos().to_f32_lossy();
        let target = BlockPos::new(9, 100, 10);
        let terrain = world.level.read_chunk_sync(&chunk, Arc::clone).unwrap();
        let previous = world.get_block_state_id(&target);
        let dirt = Block::DIRT.default_state.id;
        terrain.set_block_absolute_y(9, 100, 10, dirt);
        let step = entity.next_step.swap(100.0);
        let tick = client.input_tick.load(Relaxed) + 1;
        let at = Instant::now() + TICK_PERIOD * 50;
        let queue = |x, offset, action, block| {
            client.enqueue_play_input(
                player,
                auth_input_packet(
                    Vector3::new(x, wire.y, wire.z),
                    tick + offset,
                    entity.yaw.load(),
                    &[InputData::VerticalCollision, InputData::PerformBlockActions],
                    None,
                    None,
                    &[(action, block)],
                ),
            );
        };
        let moved = wire.x + 0.25;
        queue(moved, 0, StartDestroyBlock, target);
        tick_region(world, chunk, at);
        assert_eq!(entity.pos.load().x, f64::from(moved));
        assert!(player.mining.load(Relaxed));
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        tick_region(world, chunk, at + TICK_PERIOD);
        let server = world.server.upgrade().unwrap();
        // The clock can advance only from the pose that started the dig.
        assert_eq!(
            client.mining_prediction_ticks(&server, player, world, target, dirt, 1),
            Some(2)
        );

        let cancelled = moved + 0.125;
        queue(cancelled, 1, AbortDestroyBlock, BlockPos::new(0, 0, 0));
        tick_region(world, chunk, at + TICK_PERIOD * 2);
        assert!(!player.mining.load(Relaxed));
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        assert_eq!(world.get_block_state_id(&target), dirt);

        let distance = || player.get_custom_stat(CustomStatistic::WalkOneCm);
        let previous_distance = distance();
        let tool = player.hold_bedrock_inventory_edit();
        let deferred = cancelled + 0.25;
        queue(deferred, 2, StartDestroyBlock, target);
        tick_region(world, chunk, at + TICK_PERIOD * 3);
        assert_eq!(entity.pos.load().x, f64::from(deferred));
        assert_eq!(distance() - previous_distance, 25);
        assert!(!player.mining.load(Relaxed));
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        drop(tool);
        client.drain_world_input(player, None, Some(world), 1);
        assert!(player.mining.load(Relaxed));
        assert_eq!(*player.mining_pos.lock().unwrap(), target);
        assert_eq!(distance() - previous_distance, 25);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        // The first stationary frame after a walk still needs to settle its movement.
        queue(deferred, 3, AbortDestroyBlock, target);
        tick_region(world, chunk, at + TICK_PERIOD * 4);
        assert!(player.mining.load(Relaxed));
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        client.drain_world_input(player, None, Some(world), 1);
        assert!(!player.mining.load(Relaxed));

        let tool = player.hold_bedrock_inventory_edit();
        queue(deferred + 0.125, 4, StartDestroyBlock, target);
        tick_region(world, chunk, at + TICK_PERIOD * 5);
        let pose = entity.pos.load();
        assert_eq!(pose.x, f64::from(deferred) + 0.125);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        drop(tool);
        let updated = pose.add_raw(0.0, 0.0, 0.25);
        entity.set_pos(updated);
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(entity.pos.load(), updated);
        assert!(!player.mining.load(Relaxed));
        entity.set_pos(pose);

        entity.next_step.store(step);
        terrain.set_block_absolute_y(9, 100, 10, previous);
    }

    fn verify_grounded_sprints(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        use crate::entity::player::statistics::CustomStatistic;

        let entity = player.get_entity();
        let position = player.bedrock_pos().to_f32_lossy();
        let at = Instant::now() + TICK_PERIOD * 40;
        let start = client.input_tick.load(Relaxed) + 1;
        let grounded_sprint = [InputData::VerticalCollision, InputData::SprintDown];
        queue_auth_input(
            client,
            player,
            position,
            start,
            entity.yaw.load(),
            &[
                InputData::VerticalCollision,
                InputData::SprintDown,
                InputData::StartSprinting,
            ],
        );
        client.drain_world_input(player, None, Some(world), 1);
        assert!(entity.is_sprinting());
        player.set_exhaustion(4.0);

        let sprint = |x, tick| {
            queue_auth_input(
                client,
                player,
                Vector3::new(x, position.y, position.z),
                tick,
                entity.yaw.load(),
                &grounded_sprint,
            );
        };
        let distance = || player.get_custom_stat(CustomStatistic::SprintOneCm);
        let check_exhaustion = |expected: f32| {
            assert!((player.get_exhaustion() - expected).abs() < 0.000_001);
        };
        sprint(9.125, start + 1);
        sprint(9.375, start + 2);
        tick_region(world, chunk, at);
        assert_eq!(entity.pos.load().x, 9.375);
        assert_eq!(distance(), 50);
        assert_eq!(player.get_custom_stat(CustomStatistic::WalkOneCm), 87);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        // The same regional tick spends the exhaustion recorded by these moves.
        assert_eq!(player.hunger_manager.saturation.load(), 4.0);
        check_exhaustion(0.05);

        player.hunger_manager.tick(player);
        assert_eq!(player.hunger_manager.saturation.load(), 4.0);
        check_exhaustion(0.05);

        // A region does not wait for the hunger state or apply the sprint twice.
        let hunger = player.abilities.lock().unwrap();
        sprint(9.5, start + 3);
        tick_region(world, chunk, at + TICK_PERIOD);
        assert_eq!(entity.pos.load().x, 9.5);
        assert_eq!(distance(), 50);
        check_exhaustion(0.05);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        drop(hunger);
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(distance(), 62);
        check_exhaustion(0.063);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        queue_auth_input(
            client,
            player,
            player.bedrock_pos().to_f32_lossy(),
            start + 4,
            entity.yaw.load(),
            &[InputData::VerticalCollision, InputData::StopSprinting],
        );
        client.drain_world_input(player, None, Some(world), 1);
        assert!(!entity.is_sprinting());
    }

    fn verify_walking_inventory(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        chunk: Vector2<i32>,
    ) {
        use crate::entity::player::statistics::CustomStatistic;

        let entity = player.get_entity();
        let position = player.bedrock_pos().to_f32_lossy();
        let inventory = &player.inventory;
        let first = inventory.get_slot(10);
        let second = inventory.get_slot(11);
        inventory.set_slot(10, ItemStack::new(3, &Item::DIAMOND));
        inventory.set_slot(11, ItemStack::EMPTY.clone());
        let distance = || player.get_custom_stat(CustomStatistic::WalkOneCm);
        let previous_distance = distance();
        let counts = || {
            [
                inventory.get_slot(10).item_count,
                inventory.get_slot(11).item_count,
            ]
        };
        let step = entity.next_step.swap(100.0);
        let next = |x, tick, request| {
            client.enqueue_play_input(
                player,
                inline_inventory_swap(
                    player,
                    Vector3::new(x, position.y, position.z),
                    tick,
                    entity.yaw.load(),
                    request,
                ),
            );
        };
        let at = Instant::now() + TICK_PERIOD * 44;
        let start = client.input_tick.load(Relaxed) + 1;
        next(9.25, start, -33);
        tick_region(world, chunk, at);
        assert_eq!(entity.pos.load().x, 9.25);
        assert_eq!(counts(), [0, 3]);
        assert_eq!(distance() - previous_distance, 25);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        // The pose is committed while the footstep and inventory still wait.
        entity.next_step.store(0.0);
        next(9.0, start + 1, -34);
        tick_region(world, chunk, at + TICK_PERIOD);
        assert_eq!(entity.pos.load().x, 9.0);
        assert_eq!(counts(), [0, 3]);
        assert_eq!(distance() - previous_distance, 25);
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(counts(), [3, 0]);
        assert_eq!(distance() - previous_distance, 50);

        // An inventory conflict can outlive a completed step. A newer
        // teleport invalidates that pending request without replaying movement.
        entity.next_step.store(100.0);
        let edit = player.try_regional_inventory_edit().unwrap();
        next(8.75, start + 2, -35);
        tick_region(world, chunk, at + TICK_PERIOD * 2);
        assert_eq!(entity.pos.load().x, 8.75);
        assert_eq!(distance() - previous_distance, 75);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        assert_eq!(counts(), [3, 0]);
        drop(edit);
        let teleport = entity.pos.load().add_raw(-0.5, 0.0, 0.0);
        player.request_teleport(teleport, 0.0, 0.0);
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(entity.pos.load(), teleport);
        assert_eq!(distance() - previous_distance, 75);
        assert_eq!(counts(), [3, 0]);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        queue_auth_input(
            client,
            player,
            player.bedrock_pos().to_f32_lossy(),
            start + 3,
            0.0,
            &[InputData::VerticalCollision, InputData::HandledTeleport],
        );
        client.drain_world_input(player, None, Some(world), 1);
        assert!(player.awaiting_teleport.lock().unwrap().is_none());
        inventory.set_slot(10, first);
        inventory.set_slot(11, second);
        entity.next_step.store(step);
    }

    fn verify_grounded_chunk_crossings(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        origin: Vector2<i32>,
    ) {
        use crate::entity::player::statistics::CustomStatistic;
        use sculith_world::{chunk::ChunkData, cylindrical_chunk_iterator::Cylindrical};

        let destination = Vector2::new(origin.x + 1, origin.y);
        world
            .level
            .loaded_chunks
            .entry(destination)
            .or_insert_with(|| ChunkData::empty_sync(destination.x, destination.y));
        world.forced_chunks.lock().unwrap().insert(destination);
        world.update_active_chunks();
        world.tick_chunks();
        assert_eq!(
            world.region_layout.load().owner(origin),
            world.region_layout.load().owner(destination)
        );
        seed_walk_floor(world, 14..=17);
        let entity = player.get_entity();
        entity.set_pos(Vector3::new(15.75, 100.0, 8.0));
        let position = player.bedrock_pos().to_f32_lossy();
        entity.set_pos(player.feet_from_bedrock_pos(position.to_f64()));
        entity.next_step.store(10.0);
        let mut config = (*player.config.load_full()).clone();
        config.view_distance = std::num::NonZeroU8::new(4).unwrap();
        player.config.store(Arc::new(config));
        world
            .entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), world);
        crate::world::chunker::update_position(player);
        let view = player.watched_section.load();
        let simulation_chunk = || {
            player
                .held_chunk_tickets
                .lock()
                .unwrap()
                .simulation
                .unwrap()
                .0
        };
        assert_eq!(simulation_chunk(), origin);
        player
            .chunk_sender
            .lock()
            .unwrap()
            .mark_sent_out_of_band(destination);

        let slots = [player.inventory.get_slot(10), player.inventory.get_slot(11)];
        player
            .inventory
            .set_slot(10, ItemStack::new(3, &Item::DIAMOND));
        player.inventory.set_slot(11, ItemStack::EMPTY.clone());
        let item_at = |slot| player.inventory.get_slot(slot).item_count;
        let inventory_move = |x, tick, request_id| {
            let position = Vector3::new(x, position.y, position.z);
            client.enqueue_play_input(
                player,
                inline_inventory_swap(player, position, tick, entity.yaw.load(), request_id),
            );
        };
        let at = Instant::now() + TICK_PERIOD * 45;
        let start = client.input_tick.load(Relaxed) + 1;
        let distance = || player.get_custom_stat(CustomStatistic::WalkOneCm);
        let before = distance();
        inventory_move(16.125, start, -36);
        queue_auth_input(
            client,
            player,
            Vector3::new(16.375, position.y, position.z),
            start + 1,
            entity.yaw.load(),
            &[InputData::VerticalCollision],
        );
        tick_region(world, origin, at);
        assert_eq!(entity.pos.load().x, 16.375);
        assert!(player.watched_section.load() == Cylindrical::new(destination, view.view_distance));
        assert_eq!(simulation_chunk(), destination);
        assert_eq!(distance() - before, 62);
        assert_eq!(item_at(11), 3);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());

        // When the client still needs the destination chunk, the world keeps
        // finalizing the move and shifting its terrain interests in FIFO.
        assert!(!player.chunk_sender.lock().unwrap().is_chunk_ready(&origin));
        inventory_move(15.875, start + 2, -37);
        tick_region(world, destination, at + TICK_PERIOD);
        assert_eq!(entity.pos.load().x, 15.875);
        assert_eq!(simulation_chunk(), destination);
        assert_eq!(distance() - before, 62);
        assert_eq!(item_at(11), 3);
        assert!(client.activity.inbound_head.lock().unwrap().is_some());
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(simulation_chunk(), origin);
        assert_eq!(distance() - before, 112);
        assert_eq!(item_at(10), 3);
        verify_inventory_waits_after_chunk_crossing(world, player, client, origin, destination);
        verify_grounded_move_recenters_view(world, player, client, origin, destination);
        for (index, stack) in [10, 11].into_iter().zip(slots) {
            player.inventory.set_slot(index, stack);
        }
        world.entity_tracker.remove_entity(player.as_ref(), world);
    }

    fn verify_inventory_waits_after_chunk_crossing(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        origin: Vector2<i32>,
        destination: Vector2<i32>,
    ) {
        let server = world.server.upgrade().unwrap();
        let layout = world.region_layout.load_full();
        let owner = layout.owner(origin).unwrap();
        let extent = layout.chunks(owner).unwrap();
        let entity = player.get_entity();
        let before = entity.pos.load();
        client.enqueue_play_input(
            player,
            inline_inventory_swap(
                player,
                player.bedrock_pos().to_f32_lossy().add_raw(0.25, 0.0, 0.0),
                client.input_tick.load(Relaxed) + 1,
                entity.yaw.load(),
                -38,
            ),
        );
        player
            .chunk_sender
            .lock()
            .unwrap()
            .mark_sent_out_of_band(destination);
        let edit = player.try_regional_inventory_edit().unwrap();
        let mut entered = None;
        assert!(!client.drain_regional_input(
            player,
            &mut RegionalMoveContext {
                server: &server,
                extent,
                java_recipients: &mut rustc_hash::FxHashMap::default(),
            },
            TickDeadline {
                at: Instant::now(),
                period: TICK_PERIOD
            },
            |chunk| layout.owner(chunk) == Some(owner),
            |chunk| entered = Some(chunk),
        ));
        assert_eq!(entered, Some(destination));
        assert_eq!(entity.pos.load().x, 16.125);
        assert_eq!(player.inventory.get_slot(10).item_count, 3);
        assert_eq!(
            player
                .held_chunk_tickets
                .lock()
                .unwrap()
                .simulation
                .unwrap()
                .0,
            destination
        );
        drop(edit);
        client.drain_world_input(player, None, Some(world), 1);
        assert_eq!(entity.pos.load().x, 16.125);
        assert_eq!(player.inventory.get_slot(11).item_count, 3);
        entity.set_pos(before);
        crate::world::chunker::update_position(player);
    }

    fn verify_grounded_move_recenters_view(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        origin: Vector2<i32>,
        destination: Vector2<i32>,
    ) {
        use sculith_protocol::bedrock::client::network_chunk_publisher_update::CNetworkChunkPublisherUpdate;

        let entity = player.get_entity();
        let before = entity.pos.load();
        let previous_config = player.config.load_full();
        let mut config = (*previous_config).clone();
        config.view_distance = std::num::NonZeroU8::new(2).unwrap();
        player.config.store(Arc::new(config));
        crate::world::chunker::update_position(player);
        assert_eq!(player.watched_section.load().center, origin);
        let departing = origin.add_raw(-3, 0);
        let entering = destination.add_raw(3, 0);
        assert!(world.level.is_chunk_watched(&departing));
        assert!(!world.level.is_chunk_watched(&entering));
        let mut sender = player.chunk_sender.lock().unwrap();
        sender.mark_sent_out_of_band(destination);
        sender.mark_sent_out_of_band(departing);
        drop(sender);
        let mut outgoing = client.outgoing_packet_queue_recv.try_lock().unwrap();
        let outgoing = outgoing.as_mut().unwrap();
        while outgoing.try_recv().is_ok() {}
        client.enqueue_play_input(
            player,
            inline_inventory_swap(
                player,
                player.bedrock_pos().to_f32_lossy().add_raw(0.25, 0.0, 0.0),
                client.input_tick.load(Relaxed) + 1,
                entity.yaw.load(),
                -39,
            ),
        );
        tick_region(world, origin, Instant::now() + TICK_PERIOD * 50);
        assert_eq!(entity.pos.load().x, 16.125);
        assert_eq!(player.inventory.get_slot(10).item_count, 3);
        assert!(client.activity.inbound_head.lock().unwrap().is_none());
        let published = player.watched_section.load();
        assert_eq!(published.center, destination);
        assert!(*player.registered_chunk_view.lock().unwrap() == Some(published));
        assert!(client.chunk_view_published());
        let tickets = player.held_chunk_tickets.lock().unwrap();
        assert_eq!(tickets.view.unwrap().0, destination);
        assert_eq!(tickets.simulation.unwrap().0, destination);
        drop(tickets);
        assert!(!world.level.is_chunk_watched(&departing));
        assert!(world.level.is_chunk_watched(&entering));
        let sender = player.chunk_sender.lock().unwrap();
        assert!(!sender.is_chunk_ready(&departing));
        assert!(sender.is_chunk_ready(&destination));
        drop(sender);

        let mut updates = Vec::new();
        while let Ok(packet) = outgoing.try_recv() {
            let (id, payload) = super::super::split_raw_packet(&packet.data).unwrap();
            if i32::from(id) == CNetworkChunkPublisherUpdate::PACKET_ID {
                let update = CNetworkChunkPublisherUpdate::read(&mut payload.as_ref()).unwrap();
                updates.push((update.pos_for_view, update.new_radius.0));
            }
        }
        assert_eq!(updates, [(BlockPos::new(24, 100, 8), 32)]);
        player.config.store(previous_config);
        entity.set_pos(before);
        crate::world::chunker::update_position(player);
    }

    pub async fn play_input_session(
        directory: &tempfile::TempDir,
    ) -> (Arc<Server>, Arc<World>, Arc<Player>, Arc<BedrockClient>) {
        play_content_session(directory, "auto").await
    }

    pub async fn play_content_session(
        directory: &tempfile::TempDir,
        modules: &str,
    ) -> (Arc<Server>, Arc<World>, Arc<Player>, Arc<BedrockClient>) {
        play_session_with_links(directory, modules, false).await
    }

    async fn play_session_with_links(
        directory: &tempfile::TempDir,
        modules: &str,
        allow_links: bool,
    ) -> (Arc<Server>, Arc<World>, Arc<Player>, Arc<BedrockClient>) {
        play_session_with_roles(
            directory,
            modules,
            allow_links,
            uuid::Uuid::new_v4(),
            &sculith_config::Roles::default(),
        )
        .await
    }

    async fn play_session_with_roles(
        directory: &tempfile::TempDir,
        modules: &str,
        allow_links: bool,
        login: uuid::Uuid,
        roles: &sculith_config::Roles,
    ) -> (Arc<Server>, Arc<World>, Arc<Player>, Arc<BedrockClient>) {
        let basic = BasicConfiguration {
            vanilla_modules: modules.into(),
            packs_directory: directory.path().join("packs"),
            default_level_name: directory
                .path()
                .join("world")
                .to_string_lossy()
                .into_owned(),
            allow_chat_reports: false,
            allow_nether: false,
            allow_end: false,
            ..Default::default()
        };
        let mut advanced = AdvancedConfiguration::default();
        advanced.world.generator = WorldPreset::Flat;
        advanced.networking.bedrock.online_mode = allow_links;
        if allow_links {
            advanced.player_data.allow_player_links = true;
            advanced.networking.java.online_mode = true;
            advanced.networking.java.authentication.enabled = true;
            advanced.networking.java.encryption = true;
            advanced.networking.bedrock.authentication.enabled = true;
            // The fixture only exercises command dispatch after admission.
            advanced.networking.bedrock.authentication.url = Some("http://127.0.0.1:1".into());
        }
        advanced.advancement.enabled = false;
        let server = Server::new_with_roles(
            basic,
            advanced,
            TelemetryConfig::default(),
            VanillaData::default(),
            Vec::new(),
            roles,
        )
        .await
        .unwrap();
        let world = server.worlds.load()[0].clone();
        let address = "127.0.0.1:0".parse().unwrap();
        let client = Arc::new(BedrockClient::new(
            1,
            super::super::NetherNetSession::test_session(address).await,
            address,
            Arc::default(),
            PacketRateLimiter::new(false, 0.0, 0.0),
            Arc::downgrade(&server),
        ));
        let player = Arc::new(Player::new(
            Arc::new(ClientPlatform::Bedrock(client.clone())),
            GameProfile {
                id: login,
                name: "RegionalInput".into(),
                properties: sculith_util::arc_cell::ArcCell::default(),
                profile_actions: None,
            },
            PlayerConfig::default(),
            &world,
            GameMode::Survival,
        ));
        player.initial_spawn_complete.store(true, Relaxed);
        world.players.store(Arc::new(vec![player.clone()]));
        (server, world, player, client)
    }

    #[tokio::test]
    async fn authenticated_role_can_toggle_tps_without_op() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::command::CommandSender;

        let directory = tempfile::tempdir()?;
        let login = uuid::Uuid::new_v4();
        let mut roles = sculith_config::Roles::default();
        roles.0.insert(
            "monitor".into(),
            sculith_config::CommandRole {
                members: vec![login],
                allow: vec!["sculith:command.tps".into()],
                deny: vec![crate::world::BUILD_AT_SPAWN.into()],
            },
        );
        let (server, world, player, client) =
            play_session_with_roles(&directory, "auto", true, login, &roles).await;
        assert!(player.has_permission(&server, "sculith:command.tps"));
        assert!(!player.has_permission(&server, "sculith:command.tps.extra"));
        let manager = &server.plugin_manager;
        let context = crate::plugin::Context::new(
            crate::plugin::PluginMetadata {
                name: "role-check".into(),
                version: "0.1.0".into(),
                authors: Vec::new(),
                description: String::new(),
                dependencies: Vec::new(),
                permissions: Vec::new(),
            },
            Arc::clone(&server),
            Arc::clone(&manager.handlers),
            Arc::clone(manager),
            Arc::default(),
        );
        assert!(context.player_has_permission(&login, "sculith:command.tps"));
        assert!(!context.player_has_permission(&login, "sculith:command.tps.extra"));
        server
            .permission_manager
            .set_permission(login, "sculith:command.*", false);
        assert!(!context.player_has_permission(&login, "sculith:command.tps"));
        server
            .permission_manager
            .unset_permission(&login, "sculith:command.*");
        assert!(context.player_has_permission(&login, "sculith:command.tps"));
        assert!(!player.has_permission(&server, "minecraft:command.op"));
        let source = CommandSender::Player(player.clone()).into_source(&server);
        let dispatcher = server.command_dispatcher.load_full();
        // Decode the same catalog the authenticated client will receive.
        let catalog = {
            use sculith_protocol::bedrock::client::available_commands::CAvailableCommands;
            crate::command::client_suggestions::send_bedrock_commands_packet(
                &player,
                &server,
                &dispatcher,
            );
            let mut packets = client.outgoing_packet_queue_recv.try_lock()?;
            let queue = packets.as_mut().ok_or("no Bedrock packet queue")?;
            let payload = std::iter::from_fn(|| queue.try_recv().ok())
                .filter_map(|packet| super::super::split_raw_packet(&packet.data))
                .find(|(id, _)| i32::from(*id) == CAvailableCommands::PACKET_ID)
                .ok_or("missing command catalog")?
                .1;
            CAvailableCommands::read(&mut payload.as_ref())?
        };
        assert!(catalog.commands.iter().any(|cmd| cmd.name == "tps"));
        assert!(!catalog.commands.iter().any(|cmd| cmd.name == "op"));
        assert_eq!(
            player.permission_lvl.load(),
            sculith_util::PermissionLvl::Zero
        );
        dispatcher
            .execute_input("tps true", &source)
            .map_err(|e| e.message.get_text())?;
        assert!(player.shows_tps_action_bar());
        assert!(
            dispatcher
                .execute_input("op RegionalInput", &source)
                .is_err()
        );
        assert_eq!(
            player.permission_lvl.load(),
            sculith_util::PermissionLvl::Zero
        );
        let spawn = world.get_spawn_location().0;
        player
            .permission_lvl
            .store(sculith_util::PermissionLvl::Four);
        assert!(world.is_in_spawn_protection(&player, &spawn));
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn builders_can_edit_spawn_without_receiving_commands() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let login = uuid::Uuid::new_v4();
        let mut roles = sculith_config::Roles::default();
        roles.0.insert(
            "builders".into(),
            sculith_config::CommandRole {
                members: vec![login],
                allow: vec![crate::world::BUILD_AT_SPAWN.into()],
                deny: vec![],
            },
        );
        let (server, world, player, client) =
            play_session_with_roles(&directory, "auto", true, login, &roles).await;
        let spawn = world.get_spawn_location().0;
        assert!(!world.is_in_spawn_protection(&player, &spawn));
        assert!(!player.has_permission(&server, "sculith:command.tps"));
        assert!(!player.has_permission(&server, "minecraft:command.op"));
        assert_eq!(
            player.permission_lvl.load(),
            sculith_util::PermissionLvl::Zero
        );
        // Temporary plugin decisions still apply, and removing them restores the role.
        server
            .permission_manager
            .set_permission(login, crate::world::BUILD_AT_SPAWN, false);
        assert!(world.is_in_spawn_protection(&player, &spawn));
        let radius = i32::try_from(server.basic_config.spawn_protection).unwrap_or(i32::MAX);
        let edge = BlockPos::new(spawn.0.x + radius, spawn.0.y, spawn.0.z);
        let outside = BlockPos::new(edge.0.x + 1, edge.0.y, edge.0.z);
        assert!(world.is_in_spawn_protection(&player, &edge));
        assert!(!world.is_in_spawn_protection(&player, &outside));
        server
            .permission_manager
            .unset_permission(&login, crate::world::BUILD_AT_SPAWN);
        assert!(!world.is_in_spawn_protection(&player, &edge));
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    struct PausedBlockAction {
        player: uuid::Uuid,
        target: BlockPos,
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl EventHandler<crate::plugin::block::block_place::BlockPlaceEvent> for PausedBlockAction {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut crate::plugin::block::block_place::BlockPlaceEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.pause(event.player.gameprofile.id, event.block_position);
            })
        }
    }

    impl PausedBlockAction {
        fn pause(&self, player: uuid::Uuid, target: BlockPos) {
            if player == self.player && target == self.target {
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
        }
    }

    impl EventHandler<crate::plugin::block::block_break::BlockBreakEvent> for PausedBlockAction {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut crate::plugin::block::block_break::BlockBreakEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if let Some(player) = &event.player {
                    self.pause(player.gameprofile.id, event.block_position);
                }
            })
        }
    }

    type MixedSession = (
        Arc<Server>,
        Arc<World>,
        [Arc<Player>; 2],
        Arc<BedrockClient>,
    );

    pub async fn mixed_block_session(directory: &tempfile::TempDir) -> MixedSession {
        mixed_content_session(directory, "auto").await
    }

    pub async fn mixed_content_session(
        directory: &tempfile::TempDir,
        modules: &str,
    ) -> MixedSession {
        mixed_session_with_links(directory, modules, false).await
    }

    pub async fn mixed_session_with_links(
        directory: &tempfile::TempDir,
        modules: &str,
        allow_links: bool,
    ) -> MixedSession {
        mixed_session_with_java(directory, modules, allow_links, None).await
    }

    pub async fn mixed_session_with_java(
        directory: &tempfile::TempDir,
        modules: &str,
        allow_links: bool,
        stream: Option<tokio::io::DuplexStream>,
    ) -> MixedSession {
        use crate::net::java::{JavaClient, pending::PendingConnection};
        use sculith_util::permission::PermissionLvl;

        let (server, world, bedrock, bedrock_client) =
            play_session_with_links(directory, modules, allow_links).await;
        // Queue inspection tests own the receiver. A world transfer waits
        // for the connection writer to frame the respawn before proceeding.
        let connected = stream.is_some();
        let stream = stream.unwrap_or_else(|| tokio::io::duplex(4096).0);
        let (read, write) = tokio::io::split(stream);
        let pending = PendingConnection::from_transport(
            Box::new(read),
            Box::new(write),
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            2,
            PacketRateLimiter::new(false, 0.0, 0.0),
            Arc::downgrade(&server),
        );
        let profile = GameProfile {
            id: uuid::Uuid::new_v4(),
            name: "PlacementJava".into(),
            properties: sculith_util::arc_cell::ArcCell::default(),
            profile_actions: None,
        };
        let mut java_client =
            JavaClient::from_pending(pending, profile.clone(), PlayerConfig::default());
        if connected {
            java_client
                .connection_state
                .store(sculith_protocol::ConnectionState::Play);
            java_client.start_outgoing_packet_task();
        }
        let java = Arc::new(Player::new(
            Arc::new(ClientPlatform::Java(java_client)),
            profile,
            PlayerConfig::default(),
            &world,
            GameMode::Survival,
        ));

        for (player, x) in [(&bedrock, 9.5), (&java, 12.5)] {
            player.initial_spawn_complete.store(true, Relaxed);
            player.set_client_loaded(true);
            player.permission_lvl.store(PermissionLvl::Four);
            player.get_entity().set_pos(Vector3::new(x, 100.0, 10.5));
        }
        world
            .players
            .store(Arc::new(vec![bedrock.clone(), java.clone()]));
        world
            .level
            .loaded_chunks
            .entry(Vector2::new(0, 0))
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(0, 0));

        (server, world, [bedrock, java], bedrock_client)
    }

    impl BedrockClient {
        pub(crate) fn check_arrival_packet(
            &self,
            player: &Player,
            expected: Vector3<f64>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            let mut queue = self.outgoing_packet_queue_recv.try_lock()?;
            let receiver = queue.as_mut().ok_or("missing Bedrock packet queue")?;
            let runtime_id = u64::try_from(player.entity_id())?;
            let mut targets = Vec::new();
            while let Ok(packet) = receiver.try_recv() {
                if let Some((id, payload)) = super::super::split_raw_packet(&packet.data)
                    && i32::from(id) == CMovePlayer::PACKET_ID
                {
                    let mut bytes = payload.as_ref();
                    let movement = CMovePlayer::read(&mut bytes)?;
                    if movement.player_runtime_id.0 == runtime_id
                        && movement.mode == CMovePlayer::MODE_TELEPORT
                    {
                        assert!(bytes.is_empty());
                        targets.push(player.feet_from_bedrock_pos(movement.position.to_f64()));
                    }
                }
            }
            assert_eq!(targets, [expected]);
            Ok(())
        }
    }

    fn seed_slab_floor(world: &Arc<World>, y: i32, z: i32) {
        use sculith_data::block_properties::{SlabType, WhiteWoolSlabLikeProperties};

        let mut slab = WhiteWoolSlabLikeProperties::default(&Block::STONE_SLAB);
        slab.r#type = SlabType::Bottom;
        let state = slab.to_state_id(&Block::STONE_SLAB);
        for x in 6..=12 {
            world.set_block_state(&BlockPos::new(x, y, z), state, BlockFlags::FORCE_STATE);
        }
    }

    fn check_wire_heights(player: &Player) {
        let offset = player.bedrock_y_offset();
        for y in [100.0, 100.0625, 100.5, 130.5, 130.9375] {
            let mut wire = Vector3::new(9.5, y + offset, 8.5).to_f32_lossy();
            assert_eq!(player.feet_from_bedrock_pos(wire.to_f64()).y, y);
            for adjacent in [wire.y.next_down(), wire.y.next_up()] {
                wire.y = adjacent;
                assert_eq!(
                    player.feet_from_bedrock_pos(wire.to_f64()).y,
                    f64::from(adjacent) - offset
                );
            }
        }
        let wire = Vector3::new(9.5, 130.51 + offset, 8.5).to_f32_lossy();
        assert_eq!(
            player.feet_from_bedrock_pos(wire.to_f64()).y,
            f64::from(wire.y) - offset
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mixed_survival_falls_from_teleports_count_the_same_distance()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::packet::CURRENT_MC_VERSION;
        use sculith_protocol::java::server::play::{
            FLAG_ON_GROUND, SConfirmTeleport, SPlayerPosition,
        };

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) =
            mixed_content_session(&directory, "all").await;
        let java_client = java.client.java().ok_or("missing Java client")?;
        java_client.version.store(CURRENT_MC_VERSION);
        seed_walk_floor(&world, 9..=12);
        seed_slab_floor(&world, 100, 9);
        check_wire_heights(&bedrock);

        let ground = [InputData::VerticalCollision];
        let mut tick = 0;
        let mut send_input = |wire, flags: &[InputData], velocity| {
            tick += 1;
            let mut payload = auth_input_header(wire, tick, 0.0, flags, [0.0, velocity, 0.0]);
            // Empty action, vehicle and control fields.
            payload.extend([0; 33]);
            client.enqueue_play_input(
                &bedrock,
                RawPacket {
                    id: SPlayerAuthInput::PACKET_ID,
                    payload: payload.into(),
                },
            );
            client.drain_world_input(&bedrock, None, Some(&world), 1);
        };

        for (z, floor, height, damage) in [
            (8.5, 100.0, 3.0, 0.0),
            (8.5, 100.0, 3.999_99, 0.0),
            (8.5, 100.0, 4.0, 1.0),
            (8.5, 100.0, 10.0, 7.0),
            (8.5, 100.0, 22.0, 19.0),
            (9.5, 100.5, 3.999_99, 0.0),
            (9.5, 100.5, 4.0, 1.0),
        ] {
            let mut y = floor + height;
            for (player, x) in [(&bedrock, 9.5), (&java, 12.5)] {
                player.living_entity.set_health(20.0);
                player.living_entity.hurt_cooldown.store(0, Relaxed);
                player.request_teleport(Vector3::new(x, y, z), 0.0, 0.0);
            }
            java_client.handle_confirm_teleport(
                &java,
                &SConfirmTeleport {
                    teleport_id: VarInt(java.teleport_id_count.load(Relaxed)),
                    position: java.position(),
                    yaw: 0.0,
                    pitch: 0.0,
                },
            );
            send_input(
                client.teleport_sent_pos.load(),
                &[InputData::HandledTeleport],
                0.0,
            );

            let mut speed = 0.0;
            while y > floor {
                speed = (speed + 0.08) * f64::from(0.98f32);
                y = (y - speed).max(floor);
                let landed = y == floor;
                let wire = Vector3::new(9.5, y + bedrock.bedrock_y_offset(), z).to_f32_lossy();
                send_input(
                    wire,
                    if landed { &ground } else { &[] },
                    if landed { -0.08 } else { -speed as f32 },
                );
                java_client.handle_position(
                    &java,
                    &server,
                    &SPlayerPosition {
                        position: Vector3::new(12.5, y, z),
                        collision: if landed { FLAG_ON_GROUND } else { 0 },
                    },
                );
            }
            for player in [&bedrock, &java] {
                let living = &player.living_entity;
                assert!(player.get_entity().on_ground.load(Relaxed));
                assert_eq!(living.fall_distance.load(), 0.0);
                assert_eq!(living.health.load(), 20.0 - damage, "fall of {height}");
                assert_eq!(player.position().y, floor);
            }
        }
        world.players.store(Arc::default());
        java_client.close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mixed_slab_landings_keep_the_bottom_row_of_tnt_exposure()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::tnt::TNTEntity;
        use sculith_data::packet::CURRENT_MC_VERSION;
        use sculith_protocol::java::server::play::{FLAG_ON_GROUND, SPlayerPosition};
        use sculith_util::Difficulty;

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) =
            mixed_content_session(&directory, "all").await;
        let java_client = java.client.java().ok_or("missing Java client")?;
        java_client.version.store(CURRENT_MC_VERSION);
        world.set_difficulty(Difficulty::Normal);
        seed_slab_floor(&world, 130, 8);
        for (player, x) in [(&bedrock, 6.5), (&java, 10.5)] {
            player.get_entity().set_pos(Vector3::new(x, 131.0, 8.5));
            player.living_entity.record_max_health(100.0);
            player.living_entity.set_health(100.0);
        }

        // At this height the f32 eye position decodes slightly inside the slab.
        let wire = Vector3::new(6.5, 130.5 + bedrock.bedrock_y_offset(), 8.5).to_f32_lossy();
        client.client_delta.store(Vector3::new(0.0, -0.5, 0.0));
        let ground = [InputData::VerticalCollision];
        queue_auth_input(&client, &bedrock, wire, 1, 0.0, &ground);
        client.drain_world_input(&bedrock, None, Some(&world), 1);
        java_client.handle_position(
            &java,
            &server,
            &SPlayerPosition {
                position: Vector3::new(10.5, 130.5, 8.5),
                collision: FLAG_ON_GROUND,
            },
        );

        for player in [&bedrock, &java] {
            assert!(player.get_entity().on_ground.load(Relaxed));
        }

        let center = Vector3::new(8.5, 130.5, 8.5);
        let tnt = Arc::new(TNTEntity::new(
            Entity::new(world.clone(), center, &EntityType::TNT),
            TNTEntity::DEFAULT_POWER,
            1,
        ));
        assert!(world.spawn_entity(tnt.clone()));
        tnt.tick(tnt.as_ref(), &server);
        for player in [&bedrock, &java] {
            let lost = 100.0 - player.living_entity.health.load();
            assert!((lost - 37.741_8).abs() < 0.001, "lost {lost}");
            assert_eq!(player.position().y, 130.5);
        }

        world.players.store(Arc::default());
        java_client.close();
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    fn select_dragon_weapon(
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        slot: u8,
        expected_damage: f64,
    ) {
        use sculith_data::attributes::Attributes;

        client.enqueue_play_input(
            player,
            RawPacket {
                id: SPlayerHotbar::PACKET_ID,
                payload: vec![slot, 0, 1].into(),
            },
        );
        client.drain_world_input(player, None, Some(&player.world()), 1);
        assert_eq!(player.inventory.get_selected_slot(), slot);
        let attack = &Attributes::ATTACK_DAMAGE;
        let damage = player.living_entity.get_attribute_value(attack);
        assert_eq!(damage, expected_damage);
    }

    fn critical_actors(client: &BedrockClient) -> Result<Vec<u64>, Box<dyn std::error::Error>> {
        use sculith_protocol::bedrock::server::animate::{AnimateAction, SAnimate};

        let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
        let receiver = queue.as_mut().ok_or("missing outgoing packets")?;
        let mut actors = Vec::new();
        while let Ok(packet) = receiver.try_recv() {
            let (id, bytes) = super::super::split_raw_packet(&packet.data).ok_or("frame")?;
            if i32::from(id) == SAnimate::PACKET_ID {
                let mut data = bytes.as_ref();
                let animation = SAnimate::read(&mut data)?;
                assert!(data.is_empty());
                if animation.action == AnimateAction::CriticalHit {
                    actors.push(animation.target_actor_runtime_id.0);
                }
            }
        }
        Ok(actors)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bedrock_dragon_hits_use_reachable_parts_of_the_reported_actor()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::boss::ender_dragon::EnderDragonEntity;
        use sculith_data::attributes::Attributes;
        use sculith_util::version::BedrockMinecraftVersion;

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (_server, world, [player, _], client) = mixed_content_session(&directory, "all").await;
        player
            .living_entity
            .set_attribute_base(&Attributes::ATTACK_DAMAGE, 8.0);
        player.set_client_loaded(true);
        player.inventory.set_slot(1, ItemStack::new(1, &Item::MACE));
        let origin = Vector3::new(8.0, 100.0, 8.0);
        for protocol in [2225, 2259] {
            client.protocol_version.store(protocol, Relaxed);
            client
                .version
                .store(BedrockMinecraftVersion::from_protocol(protocol));
            let swing = |id, reported: &ItemStack| -> Result<(), Box<dyn std::error::Error>> {
                let mut payload = vec![0, 0, 3, 0];
                VarULong(u64::try_from(id)?).write(&mut payload)?;
                VarInt(1).write(&mut payload)?;
                let selected = player.inventory.get_selected_slot();
                VarInt(i32::from(selected)).write(&mut payload)?;
                payload.push(0);
                NetworkItemDescriptor::for_protocol(reported, protocol == 2225)
                    .write(&mut payload)?;
                payload.extend_from_slice(&[0; 24]);
                client.enqueue_play_input(
                    &player,
                    RawPacket {
                        id: SInventoryTransaction::PACKET_ID,
                        payload: payload.into(),
                    },
                );
                client.drain_world_input(&player, None, Some(&world), 1);
                Ok(())
            };
            for (eye, yaw, damage) in [
                // Inside the enclosing box, far from every part.
                (Vector3::new(15.5, 107.5, 15.5), 0.0, 0.0),
                // Exactly four blocks from the neck is outside survival reach.
                (Vector3::new(8.0, 101.5, -3.0), 0.0, 0.0),
                (Vector3::new(8.0, 101.5, -2.875), 0.0, 8.0),
                // Between neck and body, looking at each in turn.
                (Vector3::new(8.0, 101.5, 4.75), 180.0, 8.0),
                (Vector3::new(8.0, 101.5, 4.75), 0.0, 3.0),
                // A touch away from the crosshair selects the nearer body.
                (Vector3::new(8.0, 101.5, 4.75), 90.0, 3.0),
            ] {
                let base = Entity::new(world.clone(), origin, &EntityType::ENDER_DRAGON);
                base.set_rotation(0.0, 0.0);
                let id = base.entity_id;
                let dragon = EnderDragonEntity::new(base);
                world.spawn_entity_non_save(dragon.clone());
                let health = &dragon.mob_entity.living_entity.health;
                let before = health.load();
                let entity = player.get_entity();
                entity.set_pos(Vector3::new(eye.x, eye.y - entity.get_eye_height(), eye.z));
                entity.set_rotation(yaw, 0.0);
                player.last_attacked_ticks.store(100, Relaxed);

                swing(id, &player.inventory.held_item())?;
                assert!(!client.has_waiting_input());
                assert_eq!(health.load(), before - damage, "{protocol} {eye:?} {yaw}");
                assert_eq!(player.last_attacked_ticks.load(Relaxed) == 0, damage > 0.0);
                let attacked = player.living_entity.last_attacking_id.load(Relaxed) == id;
                assert_eq!(attacked, damage > 0.0);
                world.remove_entity(dragon.as_ref());
            }

            let base = Entity::new(world.clone(), origin, &EntityType::ENDER_DRAGON);
            base.set_rotation(0.0, 0.0);
            let id = base.entity_id;
            let dragon = EnderDragonEntity::new(base);
            world.spawn_entity_non_save(dragon.clone());
            player.get_entity().set_pos(Vector3::new(8.0, 100.0, 4.75));
            player.get_entity().set_rotation(0.0, 0.0);
            select_dragon_weapon(&player, &client, 1, 13.0);
            player.get_entity().on_ground.store(false, Relaxed);
            player.living_entity.fall_distance.store(3.0);
            player.last_attacked_ticks.store(100, Relaxed);
            // A stale empty-hand report must not consume a mace smash.
            swing(id, ItemStack::EMPTY)?;
            assert_ne!(player.living_entity.last_attacking_id.load(Relaxed), id);
            assert_eq!(player.last_attacked_ticks.load(Relaxed), 100);
            assert_eq!(player.living_entity.fall_distance.load(), 3.0);
            assert!(critical_actors(&client)?.is_empty());
            swing(id, &player.inventory.held_item())?;
            assert_eq!(player.living_entity.last_attacking_id.load(Relaxed), id);
            assert_eq!(player.living_entity.fall_distance.load(), 0.0);
            assert_eq!(critical_actors(&client)?, [u64::try_from(id)?]);
            select_dragon_weapon(&player, &client, 0, 8.0);
            world.remove_entity(dragon.as_ref());
        }
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mixed_players_share_java_reach_and_actor_picking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::attributes::Attributes;
        use sculith_protocol::{
            bedrock::server::actor_pick_request::SActorPickRequest,
            java::server::play::SPickItemFromEntity,
        };

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (_server, world, [bedrock, java], bedrock_client) =
            mixed_content_session(&directory, "pigs").await;
        let block = BlockPos::new(14, 101, 8);
        let pig = crate::entity::r#type::from_type(
            &EntityType::PIG,
            Vector3::new(14.0, 100.0, 8.5),
            &world,
            uuid::Uuid::new_v4(),
        );
        world.add_entity_silent(pig.clone());
        let bounds = pig.get_entity().bounding_box.load();
        let entity_id = pig.get_entity().entity_id;
        let set_eye = |player: &Player, x, y| {
            let entity = player.get_entity();
            entity.set_pos(Vector3::new(x, y - entity.get_eye_height(), 8.5));
        };
        let actor_eye_y = f64::midpoint(bounds.min.y, bounds.max.y);

        for player in [&bedrock, &java] {
            assert_eq!(player.block_interaction_range(), 4.5);
            assert_eq!(player.entity_interaction_range(), 3.0);
            for (block_range, entity_range) in [(2.0, 1.0), (6.0, 7.0), (4.5, 3.0)] {
                let living = &player.living_entity;
                living.set_attribute_base(&Attributes::BLOCK_INTERACTION_RANGE, block_range);
                living.set_attribute_base(&Attributes::ENTITY_INTERACTION_RANGE, entity_range);
                assert_eq!(player.block_interaction_range(), block_range);
                assert_eq!(player.entity_interaction_range(), entity_range);
                for (offset, accepted) in [(0.0, false), (0.125, true)] {
                    set_eye(player, 14.0 - (block_range + 1.0) + offset, 101.5);
                    assert_eq!(player.can_interact_with_block_at(&block, 1.0), accepted);
                    if player.client.bedrock().is_some() {
                        assert_eq!(
                            player.try_bedrock_block_reach(&block, GameMode::Survival, 1.0),
                            Some(accepted)
                        );
                    }
                    set_eye(
                        player,
                        bounds.min.x - (entity_range + 1.0) + offset,
                        actor_eye_y,
                    );
                    assert_eq!(player.can_interact_with_entity(pig.as_ref(), 1.0), accepted);
                }
            }
        }
        let attributes = bedrock
            .living_entity
            .attributes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            bedrock.try_bedrock_block_reach(&block, GameMode::Survival, 1.0),
            None
        );
        drop(attributes);

        let java_client = java.client.java().ok_or("missing test Java connection")?;
        for player in [&bedrock, &java] {
            assert!(player.set_gamemode(GameMode::Creative));
            assert_eq!(player.block_interaction_range(), 5.0);
            assert_eq!(player.entity_interaction_range(), 5.0);
            let pick = || {
                if let Some(client) = player.client.bedrock() {
                    client.handle_actor_pick_request(
                        player,
                        &SActorPickRequest {
                            entity_unique_id: i64::from(entity_id),
                            max_slots: 9,
                            with_data: false,
                        },
                    );
                } else {
                    java_client.handle_pick_item_from_entity(
                        player,
                        &SPickItemFromEntity {
                            id: VarInt(entity_id),
                            include_data: false,
                        },
                    );
                }
            };
            set_eye(player, bounds.min.x - 8.0, actor_eye_y);
            pick();
            assert!(player.inventory.held_item().is_empty());
            set_eye(player, bounds.min.x - 7.875, actor_eye_y);
            pick();
            assert_eq!(player.inventory.held_item().item.id, Item::PIG_SPAWN_EGG.id);
        }
        world.remove_entity(pig.as_ref());
        world.players.store(Arc::default());
        java_client.close();
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mixed_placement_enforces_shared_survival_reach()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::java::play::BlockPlacingError;
        use sculith_protocol::java::server::play::SUseItemOn;

        let directory = tempfile::tempdir()?;
        let (server, world, [bedrock, java], bedrock_client) =
            mixed_block_session(&directory).await;
        let java_client = java.client.java().ok_or("missing test Java connection")?;
        for (player, z) in [(&bedrock, 8), (&java, 11)] {
            let support = BlockPos::new(14, 101, z);
            let target = BlockPos::new(14, 102, z);
            world.set_block_state(
                &support,
                Block::STONE.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            player
                .inventory
                .set_held_item(ItemStack::new(2, &Item::GLASS));

            for (x, accepted) in [(8.25, false), (8.625, true)] {
                player
                    .get_entity()
                    .set_pos(Vector3::new(x, 100.0, f64::from(z) + 0.5));
                if player.client.bedrock().is_some() {
                    queue_block_placement(
                        player,
                        &bedrock_client,
                        support,
                        &player.inventory.held_item(),
                    );
                    bedrock_client.drain_world_input(player, None, Some(&world), 1);
                } else {
                    let result = java_client.handle_use_item_on(
                        player,
                        &SUseItemOn {
                            hand: VarInt(0),
                            position: support,
                            face: VarInt(1),
                            cursor_pos: Vector3::new(0.5, 1.0, 0.5),
                            inside_block: false,
                            is_against_world_border: false,
                            sequence: VarInt(i32::from(accepted)),
                        },
                        &server,
                    );
                    if accepted {
                        assert!(result.is_ok(), "{result:?}");
                    } else {
                        assert!(matches!(result, Err(BlockPlacingError::BlockOutOfReach)));
                    }
                }
                assert_eq!(
                    world.get_block_state_id(&target),
                    if accepted { Block::GLASS } else { Block::AIR }
                        .default_state
                        .id
                );
                assert_eq!(
                    player.inventory.held_item().item_count,
                    if accepted { 1 } else { 2 }
                );
            }
        }
        world.players.store(Arc::default());
        java_client.close();
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn chunk_delivery_pairs_only_actors_in_ready_batch_chunks()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::packet::CURRENT_MC_VERSION;
        use sculith_protocol::bedrock::client::add_actor::CAddActor;
        use sculith_world::cylindrical_chunk_iterator::Cylindrical;
        use std::{io::Error, num::NonZero, sync::PoisonError};

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (_server, world, [bedrock, java], bedrock_client) =
            mixed_content_session(&directory, "pigs").await;
        java.client
            .java()
            .ok_or_else(|| Error::other("missing Java viewer"))?
            .version
            .store(CURRENT_MC_VERSION);
        let home = Vector2::new(0, 0);
        let next = Vector2::new(1, 0);
        let radius = NonZero::new(4).ok_or_else(|| Error::other("invalid fixture view radius"))?;
        let viewers = [&bedrock, &java];
        for viewer in viewers {
            viewer.watched_section.store(Cylindrical::new(home, radius));
        }
        let tracker = &world.entity_tracker;
        let track_pig = |x| {
            let entity = crate::entity::r#type::from_type(
                &EntityType::PIG,
                Vector3::new(x, 100.0, 10.5),
                &world,
                uuid::Uuid::new_v4(),
            );
            tracker.add_entity(&entity, &world);
            tracker
                .get_tracked_entity(entity.get_entity().entity_id)
                .ok_or_else(|| Error::other("pig was not tracked"))
        };
        let first = track_pig(10.5)?;
        let second = track_pig(17.5)?;
        for viewer in viewers {
            tracker.update_player_chunks(viewer, &world, &[home]);
            assert!(!first.is_seen_by(&viewer.gameprofile.id));
            let mut sender = viewer
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            sender.mark_sent_out_of_band(home);
            sender.mark_sent_out_of_band(next);
            drop(sender);
            tracker.update_player_chunks(viewer, &world, &[home]);
            assert!(first.is_seen_by(&viewer.gameprofile.id));
            assert!(!second.is_seen_by(&viewer.gameprofile.id));
            tracker.update_player_chunks(viewer, &world, &[home, next, next, home, home]);
            assert!(second.is_seen_by(&viewer.gameprofile.id));
        }

        let mut queued = bedrock_client.outgoing_packet_queue_recv.lock().await;
        let receiver = queued
            .as_mut()
            .ok_or_else(|| Error::other("missing Bedrock queue"))?;
        let mut spawns = Vec::new();
        while let Ok(packet) = receiver.try_recv() {
            if let Some((id, payload)) = super::super::split_raw_packet(&packet.data)
                && i32::from(id) == CAddActor::PACKET_ID
            {
                let spawn = CAddActor::read(&mut payload.as_ref())?;
                assert_eq!(spawn.actor_type, "minecraft:pig");
                spawns.push(spawn.target_runtime_id.0);
            }
        }
        assert_eq!(spawns, [first.entity_id as u64, second.entity_id as u64]);
        drop(queued);
        world.level.shutdown().await;
        Ok(())
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum JavaTerrainPacket {
        Start,
        Chunk(Vector2<i32>),
        End(i32),
        Spawn,
        Forget(Vector2<i32>),
    }

    struct JavaTerrainObserver {
        accepted: Vector2<i32>,
        vetoed: Vector2<i32>,
        actor: Arc<dyn EntityBase>,
        packets: mpsc::Sender<(JavaTerrainPacket, Option<bool>)>,
    }

    impl EventHandler<PacketSentEvent> for JavaTerrainObserver {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            use crate::net::java::CChunkData;
            use sculith_data::packet::CURRENT_MC_VERSION;
            use sculith_protocol::{
                MultiVersionJavaPacket, ServerPacket,
                java::client::play::{
                    CChunkBatchEnd, CChunkBatchStart, CSpawnEntity, CUnloadChunk,
                },
                ser::NetworkReadExt,
            };

            Box::pin(async move {
                if event.player.client.java().is_none() {
                    return;
                }
                let id = event.packet_id;
                let mut data = event.payload.as_ref();
                let packet = if id == CChunkBatchStart::to_id(CURRENT_MC_VERSION) {
                    JavaTerrainPacket::Start
                } else if id == CChunkData::to_id(CURRENT_MC_VERSION) {
                    let (Ok(x), Ok(z)) = (data.get_i32_be(), data.get_i32_be()) else {
                        return;
                    };
                    let position = Vector2::new(x, z);
                    event.cancelled = position == self.vetoed;
                    JavaTerrainPacket::Chunk(position)
                } else if id == CChunkBatchEnd::to_id(CURRENT_MC_VERSION) {
                    let Ok(count) = data.get_var_int() else {
                        return;
                    };
                    JavaTerrainPacket::End(count.0)
                } else if id == CUnloadChunk::to_id(CURRENT_MC_VERSION) {
                    let Ok(CUnloadChunk { x, z }) =
                        CUnloadChunk::read(&mut data, &CURRENT_MC_VERSION)
                    else {
                        return;
                    };
                    JavaTerrainPacket::Forget(Vector2::new(x, z))
                } else if id == CSpawnEntity::to_id(CURRENT_MC_VERSION)
                    && data
                        .get_var_int()
                        .is_ok_and(|id| id.0 == self.actor.get_entity().entity_id)
                {
                    JavaTerrainPacket::Spawn
                } else {
                    return;
                };
                let position = match packet {
                    JavaTerrainPacket::Chunk(position) | JavaTerrainPacket::Forget(position) => {
                        position
                    }
                    _ => self.accepted,
                };
                // The test itself may use the sender for a moment. A callback that runs
                // while its packet is sent under this lock would never get it.
                let ready = (0..1_000).find_map(|_| {
                    let sender = event.player.chunk_sender.try_lock().ok();
                    if sender.is_none() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    sender.map(|sender| sender.is_chunk_ready(&position))
                });
                let _ = self.packets.send((packet, ready));

                // Record the old locking bug without waiting on the held mutex.
                if packet == JavaTerrainPacket::Chunk(self.accepted) && ready.is_some() {
                    assert!(event.player.world().spawn_entity(self.actor.clone()));
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::too_many_lines,
        reason = "checks the same chunk stream through pairing, ACK, retry, and unload"
    )]
    async fn java_terrain_packet_callbacks_can_reenter_chunk_readiness()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::packet::CURRENT_MC_VERSION;
        use sculith_protocol::{ConnectionState, java::server::play::SChunkBatch};
        use sculith_world::{chunk::ChunkData, cylindrical_chunk_iterator::Cylindrical};
        use std::{io::Error, num::NonZero, sync::PoisonError};

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [_bedrock, java], bedrock_client) =
            mixed_content_session(&directory, "pigs").await;
        let client = java.client.java().ok_or("missing Java viewer")?;
        let accepted = Vector2::new(0, 0);
        let vetoed = Vector2::new(1, 0);
        let view = Cylindrical::new(accepted, NonZero::new(4).ok_or("invalid view radius")?);
        java.watched_section.store(view);
        world
            .level
            .loaded_chunks
            .entry(vetoed)
            .or_insert_with(|| ChunkData::empty_sync(vetoed.x, vetoed.y));
        for position in [accepted, vetoed] {
            java.chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .enqueue_chunk(position);
        }
        let actor = crate::entity::r#type::from_type(
            &EntityType::PIG,
            Vector3::new(10.5, 100.0, 10.5),
            &world,
            uuid::Uuid::new_v4(),
        );
        let actor_id = actor.get_entity().entity_id;
        let (packets, observed) = mpsc::channel();
        server.plugin_manager.register::<PacketSentEvent, _>(
            Arc::new(JavaTerrainObserver {
                accepted,
                vetoed,
                actor,
                packets,
            }),
            EventPriority::Normal,
            true,
        );
        client.version.store(CURRENT_MC_VERSION);
        client.connection_state.store(ConnectionState::Play);
        client.set_player(java.clone());

        java.tick(&server);
        client.packets_seen().await;

        let paired = world
            .entity_tracker
            .get_tracked_entity(actor_id)
            .is_some_and(|tracked| tracked.is_seen_by(&java.gameprofile.id));
        let before_ack = {
            let sender = java
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (
                sender.is_chunk_ready(&accepted),
                sender.is_chunk_ready(&vetoed),
                sender.pending_chunks.contains(&vetoed),
                sender.in_flight_batches,
            )
        };
        client.handle_chunk_batch(
            &java,
            &SChunkBatch {
                chunks_per_tick: 2.0,
            },
        );
        let epoch = java.chunk_send_epoch.load(Relaxed);
        let (acknowledged, retried_before_due, retry_positions) = {
            let mut sender = java
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let acknowledged = sender.in_flight_batches == 0 && sender.desired_rate == 2.0;
            let mut next_batch = || {
                sender.prepare_visible_batch(
                    &world.level,
                    accepted,
                    view,
                    epoch,
                    CURRENT_MC_VERSION,
                    2,
                )
            };
            let retried_before_due = (0..19).any(|_| next_batch().is_some());
            let retry_positions = next_batch().map(|batch| {
                batch
                    .chunks
                    .into_iter()
                    .map(|chunk| chunk.position)
                    .collect::<Vec<_>>()
            });
            (acknowledged, retried_before_due, retry_positions)
        };

        // The fixture assigned its initial view without requesting extra terrain.
        *java
            .registered_chunk_view
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(view);
        java.get_entity().set_pos(Vector3::new(1024.5, 100.0, 10.5));
        crate::world::chunker::update_position(&java);
        client.packets_seen().await;
        let retired = !java
            .chunk_sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_chunk_ready(&accepted);
        java.clean_up_chunk_tickets(&world.level);

        client.clear_player();
        client.close();
        bedrock_client.close().await;
        world.level.shutdown().await;

        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [
                (JavaTerrainPacket::Start, Some(false)),
                (JavaTerrainPacket::Chunk(accepted), Some(false)),
                (JavaTerrainPacket::Chunk(vetoed), Some(false)),
                (JavaTerrainPacket::End(1), Some(true)),
                (JavaTerrainPacket::Spawn, Some(true)),
                (JavaTerrainPacket::Forget(accepted), Some(false)),
            ]
        );
        assert!(paired);
        assert!(retired);
        assert_eq!(before_ack, (true, false, false, 1));
        assert!(acknowledged);
        assert!(!retried_before_due);
        assert_eq!(
            retry_positions.ok_or_else(|| Error::other("vetoed chunk not offered again"))?,
            [vetoed]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mixed_world_spawn_respects_plugin_veto_before_registration()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::plugin::api::events::entity::EntitySpawnEvent;

        struct SpawnProbe(mpsc::Sender<(i32, bool)>);

        impl EventHandler<EntitySpawnEvent> for SpawnProbe {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut EntitySpawnEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    event.cancelled = event.position.x < 11.0;
                })
            }

            fn handle<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a EntitySpawnEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    let (world, id) = (&event.world, event.entity_id);
                    assert!(world.get_entity_by_id(id).is_none());
                    assert!(!world.entity_tracker.has_entity_with_id(id));
                    let receipt = self.0.send((id, event.cancelled));
                    assert!(receipt.is_ok());
                })
            }
        }

        let directory = tempfile::tempdir()?;
        let (server, world, viewers, _) = mixed_block_session(&directory).await;
        let arrow = |x| {
            crate::entity::r#type::from_type(
                &EntityType::ARROW,
                Vector3::new(x, 100.0, 10.5),
                &world,
                uuid::Uuid::new_v4(),
            )
        };
        let unrestricted = arrow(9.5);
        assert!(world.spawn_entity(unrestricted.clone()));

        let (events, observed) = mpsc::channel();
        let probe = Arc::new(SpawnProbe(events));
        let plugins = &server.plugin_manager;
        plugins.register::<EntitySpawnEvent, _>(probe.clone(), EventPriority::Normal, false);
        let observed_only = arrow(10.0);
        assert!(world.spawn_entity(observed_only.clone()));
        plugins.register::<EntitySpawnEvent, _>(probe, EventPriority::Normal, true);

        let vetoed = arrow(10.5);
        let allowed = arrow(11.5);
        assert!(!world.spawn_entity(vetoed.clone()));
        assert!(world.spawn_entity(allowed.clone()));

        let id = |actor: &Arc<dyn EntityBase>| actor.get_entity().entity_id;
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [
                (id(&observed_only), false),
                (id(&vetoed), true),
                (id(&allowed), false),
            ],
        );
        let accepted = [&unrestricted, &observed_only, &allowed];
        for viewer in viewers {
            let world = viewer.world();
            assert!(world.get_entity_by_id(id(&vetoed)).is_none());
            assert!(!world.entity_tracker.has_entity_with_id(id(&vetoed)));
            for actor in accepted {
                let actor_id = id(actor);
                assert!(world.entity_tracker.has_entity_with_id(actor_id));
                let registered = world.get_entity_by_id(actor_id);
                assert!(registered.is_some_and(|live| Arc::ptr_eq(&live, actor)));
            }
        }
        for actor in accepted {
            world.remove_entity(actor.as_ref());
        }
        world.players.store(Arc::default());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn distant_java_join_lists_skin_without_sending_untracked_actor_data()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::bedrock_packet::{ADD_PLAYER, PLAYER_LIST, SET_ACTOR_DATA};
        use sculith_world::cylindrical_chunk_iterator::Cylindrical;
        use std::{num::NonZeroU8, sync::PoisonError};

        let directory = tempfile::tempdir()?;
        let (server, world, [viewer, joining], client) = mixed_block_session(&directory).await;
        client.set_player(viewer.clone());
        joining.initial_spawn_complete.store(false, Relaxed);
        joining
            .get_entity()
            .set_pos(Vector3::new(520.5, 100.0, 10.5));
        let chunk = Vector2::new(0, 0);
        viewer.watched_section.store(Cylindrical::new(
            chunk,
            NonZeroU8::new(4).ok_or("invalid view distance")?,
        ));
        viewer
            .chunk_sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .mark_sent_out_of_band(chunk);
        let mut queued = client.outgoing_packet_queue_recv.lock().await;
        let receiver = queued.as_mut().ok_or("missing Bedrock queue")?;
        let mut ids = || {
            let mut packets = Vec::new();
            while let Ok(packet) = receiver.try_recv() {
                let (id, _) =
                    super::super::split_raw_packet(&packet.data).ok_or("invalid Bedrock packet")?;
                packets.push(i32::from(id));
            }
            Ok::<_, &'static str>(packets)
        };
        assert!(world.commit_initial_player(&joining));
        let initial = ids()?;
        assert!(initial.contains(&PLAYER_LIST));
        assert!(!initial.contains(&ADD_PLAYER));
        assert!(!initial.contains(&SET_ACTOR_DATA));

        joining
            .get_entity()
            .set_pos(Vector3::new(12.5, 100.0, 10.5));
        world
            .entity_tracker
            .get_tracked_entity(joining.entity_id())
            .ok_or("missing tracked player")?
            .update_player(&viewer, &world);
        let paired = ids()?;
        assert!(paired.contains(&ADD_PLAYER));
        assert!(!paired.contains(&PLAYER_LIST));
        drop(queued);
        client.clear_player();
        world.level.shutdown().await;
        server.stop();
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "follows the same viewers across several sends"
    )]
    async fn regional_movement_shares_only_the_viewers_that_received_packets()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::packet::CURRENT_MC_VERSION;
        use sculith_protocol::java::client::play::CUpdateEntityRot;
        use sculith_world::cylindrical_chunk_iterator::Cylindrical;
        use std::{io::Error, num::NonZero, sync::PoisonError};

        let directory = tempfile::tempdir()?;
        let (server, world, [bedrock, java], bedrock_client) =
            mixed_block_session(&directory).await;
        let java_client = java
            .client
            .java()
            .ok_or_else(|| Error::other("missing Java viewer"))?;
        java_client.version.store(CURRENT_MC_VERSION);
        bedrock_client.set_player(bedrock.clone());

        let chunk = Vector2::new(0, 0);
        let radius = NonZero::new(4).ok_or_else(|| Error::other("invalid fixture view radius"))?;
        for viewer in [&bedrock, &java] {
            viewer
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            viewer
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .mark_sent_out_of_band(chunk);
        }

        let address = "127.0.0.1:0".parse()?;
        let mover_client = Arc::new(BedrockClient::new(
            3,
            super::super::NetherNetSession::test_session(address).await,
            address,
            Arc::default(),
            PacketRateLimiter::new(false, 0.0, 0.0),
            Arc::downgrade(&server),
        ));
        let mover = Arc::new(Player::new(
            Arc::new(ClientPlatform::Bedrock(mover_client)),
            GameProfile {
                id: uuid::Uuid::new_v4(),
                name: "RegionalMover".into(),
                properties: sculith_util::arc_cell::ArcCell::default(),
                profile_actions: None,
            },
            PlayerConfig::default(),
            &world,
            GameMode::Survival,
        ));
        mover.get_entity().set_pos(Vector3::new(10.5, 100.0, 10.5));
        let tracker = &world.entity_tracker;
        tracker.add_entity(&(mover.clone() as Arc<dyn EntityBase>), &world);
        let subject = mover.get_entity();
        let tracked = tracker
            .get_tracked_entity(subject.entity_id)
            .ok_or_else(|| Error::other("mover was not tracked"))?;
        let mut queued = bedrock_client.outgoing_packet_queue_recv.lock().await;
        let receiver = queued
            .as_mut()
            .ok_or_else(|| Error::other("missing Bedrock queue"))?;
        while receiver.try_recv().is_ok() {}
        let rotation = CUpdateEntityRot::new(subject.entity_id.into(), 1, 2, true);
        let movement = CMovePlayer::new(
            VarULong(subject.entity_id as u64),
            mover.bedrock_pos().to_f32_lossy(),
            2.0,
            1.0,
            1.0,
            CMovePlayer::MODE_NORMAL,
            true,
            VarULong(0),
            0,
            0,
            VarULong(0),
        );
        let pending = java_client
            .queued_packets_for_test()
            .ok_or_else(|| Error::other("missing Java queue"))?;
        let mut recipients = rustc_hash::FxHashMap::default();
        let mut publish = || -> Result<_, Error> {
            let (received, all) = tracker.try_publish_regional_player_move(
                &world,
                subject,
                &rotation,
                None,
                &movement,
                &mut recipients,
            );
            Ok((
                received.ok_or_else(|| Error::other("no movement viewer received a packet"))?,
                all,
            ))
        };
        let (first, all) = publish()?;
        assert!(all);
        assert_eq!(first.len(), 2);
        assert!(first.contains(&bedrock.entity_id()) && first.contains(&java.entity_id()));
        let (second, all) = publish()?;
        assert!(all);
        assert!(Arc::ptr_eq(&first, &second));

        let (partial, all) = {
            let _blocked = java
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            publish()?
        };
        assert!(!all);
        assert_eq!(partial.len(), 1);
        assert!(partial.contains(&bedrock.entity_id()));
        let (ready_again, all) = publish()?;
        assert!(all);
        assert!(Arc::ptr_eq(&first, &ready_again));

        tracked.forget_player(&bedrock);
        let (remaining, all) = publish()?;
        assert!(all);
        assert_eq!(remaining.len(), 1);
        assert!(remaining.contains(&java.entity_id()));
        assert!(first.contains(&bedrock.entity_id()));

        let mut positions = Vec::new();
        while let Ok(packet) = receiver.try_recv() {
            if let Some((id, payload)) = super::super::split_raw_packet(&packet.data)
                && i32::from(id) == CMovePlayer::PACKET_ID
            {
                positions.push(CMovePlayer::read(&mut payload.as_ref())?.position);
            }
        }
        assert_eq!(positions, [movement.position; 4]);
        assert_eq!(recipients.len(), 1);
        assert!(recipients.contains_key(&java_client.id));
        // Four successful poses, no packet for the locked viewer and one barrier.
        assert_eq!(java_client.queued_packets_for_test(), Some(pending + 4));
        crate::world::entity_tracker::EntityTracker::flush_regional_java_packets(recipients);
        assert_eq!(java_client.queued_packets_for_test(), Some(pending + 5));
        drop(queued);
        bedrock_client.clear_player();
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_java_view_preserves_demand_and_retries_while_stationary()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::world::chunker;
        use sculith_data::packet::CURRENT_MC_VERSION;
        use sculith_protocol::{
            ConnectionState, MultiVersionJavaPacket, java::client::play::CCenterChunk,
        };
        use std::sync::{PoisonError, atomic::AtomicUsize};

        struct CenterHook(AtomicUsize);
        impl EventHandler<PacketSentEvent> for CenterHook {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut PacketSentEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.player.client.java().is_none() {
                        return;
                    }
                    if event.packet_id != CCenterChunk::to_id(CURRENT_MC_VERSION) {
                        event.cancelled = true;
                        return;
                    }
                    assert!(event.player.chunk_sender.try_lock().is_ok());
                    assert!(event.player.registered_chunk_view.try_lock().is_ok());
                    match self.0.fetch_add(1, Relaxed) {
                        0 => {
                            event.cancelled = true;
                            event
                                .extra_packets
                                .push((1, bytes::Bytes::from_static(b"only extra")));
                        }
                        1 => event.payload = bytes::Bytes::from_static(&[0, 0]),
                        _ => {
                            event.cancelled = true;
                            event
                                .extra_packets
                                .push((event.packet_id, event.payload.clone()));
                        }
                    }
                })
            }
        }
        let directory = tempfile::tempdir()?;
        let (server, world, [_bedrock, java], bedrock_client) =
            mixed_block_session(&directory).await;
        let client = java.client.java().ok_or("missing Java client")?;
        client.version.store(CURRENT_MC_VERSION);
        client.connection_state.store(ConnectionState::Play);
        client.set_player(java.clone());
        java.get_entity().set_pos(Vector3::new(8.5, 100.0, 8.5));
        chunker::update_position(&java);
        let sender = || {
            java.chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        let old = java.watched_section.load();
        let epoch = java.chunk_send_epoch.load(Relaxed);
        sender().mark_sent_out_of_band(old.center);
        let hook = Arc::new(CenterHook(AtomicUsize::new(0)));
        server.plugin_manager.register::<PacketSentEvent, _>(
            hook.clone(),
            EventPriority::Normal,
            true,
        );
        let before = client.queued_packets_for_test().ok_or("missing queue")?;
        let next = Vector2::new(64, 0);
        java.get_entity().set_pos(Vector3::new(1024.5, 100.0, 8.5));
        for attempt in 1..=2 {
            chunker::update_position(&java);
            client.packets_seen().await;
            assert!(java.watched_section.load() == old);
            assert_eq!(java.chunk_send_epoch.load(Relaxed), epoch);
            assert!(sender().is_chunk_ready(&old.center));
            assert!(!sender().pending_chunks.contains(&next));
            assert_eq!(client.queued_packets_for_test(), Some(before + attempt));
        }
        // Neither rotation nor movement is required to recover the queued center.
        for _ in 0..5 {
            java.tick(&server);
            client.packets_seen().await;
            if java.watched_section.load().center == next {
                break;
            }
        }
        assert_eq!(hook.0.load(Relaxed), 3);
        assert_eq!(java.watched_section.load().center, next);
        assert_ne!(java.chunk_send_epoch.load(Relaxed), epoch);
        assert!(!sender().is_chunk_ready(&old.center));
        assert!(sender().pending_chunks.contains(&next));
        chunker::update_position(&java);
        client.packets_seen().await;
        assert_eq!(hook.0.load(Relaxed), 3);
        client.clear_player();
        client.close();
        java.clean_up_chunk_tickets(&world.level);
        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn java_center_callback_cannot_overwrite_a_newer_view()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::world::chunker;
        use sculith_data::packet::CURRENT_MC_VERSION;
        use sculith_protocol::{
            ConnectionState, MultiVersionJavaPacket, java::client::play::CCenterChunk,
        };
        use std::sync::{PoisonError, atomic::AtomicUsize};

        struct Recenter(AtomicUsize);
        impl EventHandler<PacketSentEvent> for Recenter {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut PacketSentEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.player.client.java().is_none() {
                        return;
                    }
                    // Count only center packets admitted to the actual outbound queue.
                    if event.packet_id != CCenterChunk::to_id(CURRENT_MC_VERSION) {
                        event.cancelled = true;
                        return;
                    }
                    assert!(event.player.chunk_sender.try_lock().is_ok());
                    assert!(event.player.registered_chunk_view.try_lock().is_ok());
                    let x = match self.0.fetch_add(1, Relaxed) {
                        0 => 8.5,
                        2 => 40.5,
                        _ => return,
                    };
                    event
                        .player
                        .request_teleport(Vector3::new(x, 100.0, 8.5), 0.0, 0.0);
                })
            }
        }

        let directory = tempfile::tempdir()?;
        let (server, world, [_bedrock, java], bedrock_client) =
            mixed_block_session(&directory).await;
        let client = java.client.java().ok_or("missing Java client")?;
        client.version.store(CURRENT_MC_VERSION);
        client.connection_state.store(ConnectionState::Play);
        client.set_player(java.clone());
        java.get_entity().set_pos(Vector3::new(8.5, 100.0, 8.5));
        chunker::update_position(&java);
        let sender = || {
            java.chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        let home = Vector2::new(0, 0);
        sender().mark_sent_out_of_band(home);
        server.plugin_manager.register::<PacketSentEvent, _>(
            Arc::new(Recenter(AtomicUsize::new(0))),
            EventPriority::Normal,
            true,
        );

        // First return to the held origin, then shift two columns with an
        // overlapping frontier. Neither interrupted center may reach the wire.
        for (x, target) in [(1024.5, home), (24.5, Vector2::new(2, 0))] {
            let before = client.queued_packets_for_test().ok_or("missing queue")?;
            java.get_entity().set_pos(Vector3::new(x, 100.0, 8.5));
            chunker::update_position(&java);
            client.packets_seen().await;
            let view = java.watched_section.load();
            assert_eq!(view.center, target);
            assert_eq!(client.queued_packets_for_test(), Some(before + 1));
            let held = sender();
            assert!(held.is_chunk_ready(&home));
            assert_eq!(
                held.pending_chunks.len() + 1,
                view.all_chunks_within().len()
            );
            assert!(
                view.all_chunks_within()
                    .all(|pos| pos == home || held.pending_chunks.contains(&pos))
            );
        }

        client.clear_player();
        client.close();
        java.clean_up_chunk_tickets(&world.level);
        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn java_view_return_keeps_new_demand_when_an_old_batch_is_cancelled() {
        use crate::world::chunker;
        use sculith_data::packet::CURRENT_MC_VERSION;

        let directory = tempfile::tempdir().unwrap();
        let (_server, world, [_bedrock, java], bedrock_client) =
            mixed_block_session(&directory).await;
        let java_client = java.client.java().unwrap();
        chunker::update_position(&java);
        let old_epoch = java.chunk_send_epoch.load(Relaxed);
        let view = java.watched_section.load();
        let center = view.center;
        let prepared = java
            .chunk_sender
            .lock()
            .unwrap()
            .prepare_visible_batch(&world.level, center, view, old_epoch, CURRENT_MC_VERSION, 1)
            .unwrap();
        assert_eq!(prepared.chunks[0].position, center);

        let original_position = java.get_entity().pos.load();
        java.get_entity().set_pos(Vector3::new(1024.0, 100.0, 0.0));
        chunker::update_position(&java);
        java.get_entity().set_pos(original_position);
        chunker::update_position(&java);
        let new_epoch = java.chunk_send_epoch.load(Relaxed);
        assert_ne!(old_epoch, new_epoch);
        let center_is_pending = {
            let mut sender = java.chunk_sender.lock().unwrap();
            sender.cancel_pending(&prepared, new_epoch, &[center]);
            sender.pending_chunks.contains(&center)
        };
        assert!(center_is_pending);

        world.players.store(Arc::default());
        java.clean_up_chunk_tickets(&world.level);
        java_client.close();
        bedrock_client.close().await;
        world.level.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_markers_guard_mixed_placements_and_breaks() -> std::io::Result<()> {
        use crate::world::BUILD_MARKER_BYPASS;
        use sculith_protocol::java::server::play::SUseItemOn;

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        let java_client = java
            .client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?;
        for player in [&java, &bedrock] {
            // Keep the session's spawn permission. Only deny the marker bypass.
            server.permission_manager.set_permission(
                player.gameprofile.id,
                BUILD_MARKER_BYPASS,
                false,
            );
            player
                .inventory
                .set_held_item(ItemStack::new(3, &Item::GLASS));
        }
        let place = |support: BlockPos, sequence: i32| {
            queue_block_placement(&bedrock, &client, support, &bedrock.inventory.held_item());
            client.drain_world_input(&bedrock, None, Some(&world), 1);
            assert!(
                java_client
                    .handle_use_item_on(
                        &java,
                        &SUseItemOn {
                            hand: VarInt(0),
                            position: support.offset(Vector3::new(1, 0, 0)),
                            face: VarInt(1),
                            cursor_pos: Vector3::new(0.5, 1.0, 0.5),
                            inside_block: false,
                            is_against_world_border: false,
                            sequence: VarInt(sequence),
                        },
                        &server
                    )
                    .is_ok()
            );
        };
        let support = BlockPos::new(10, 99, 8);
        let set = |x, y, block: &Block| {
            world.set_block_state(
                &BlockPos::new(x, y, 8),
                block.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
        };
        for x in [10, 11] {
            set(x, 15, &Block::DENY);
            set(x, 99, &Block::STONE);
        }
        place(support, 1);
        for (player, x) in [(&bedrock, 10), (&java, 11)] {
            assert_eq!(
                world.get_block_state_id(&BlockPos::new(x, 100, 8)),
                Block::AIR.default_state.id
            );
            assert_eq!(player.inventory.held_item().item_count, 3);
            assert!(!player.break_block(&BlockPos::new(x, 99, 8)));
            assert_eq!(
                world.get_block_state_id(&BlockPos::new(x, 99, 8)),
                Block::STONE.default_state.id
            );
            set(x, 48, &Block::ALLOW);
        }
        place(support, 2);
        for (player, x) in [(&bedrock, 10), (&java, 11)] {
            let target = BlockPos::new(x, 100, 8);
            assert_eq!(
                world.get_block_state_id(&target),
                Block::GLASS.default_state.id
            );
            assert_eq!(player.inventory.held_item().item_count, 2);
            set(x, 48, &Block::AIR);
            assert!(!player.break_block(&target));
            server.permission_manager.set_permission(
                player.gameprofile.id,
                BUILD_MARKER_BYPASS,
                true,
            );
            assert!(player.break_block(&target));
        }
        world.players.store(Arc::default());
        java_client.close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    fn tool_fixture_cases() -> [(&'static Item, &'static Block, &'static Block); 5] {
        [
            (&Item::IRON_HOE, &Block::DIRT, &Block::FARMLAND),
            (&Item::IRON_SHOVEL, &Block::DIRT, &Block::DIRT_PATH),
            (&Item::IRON_AXE, &Block::OAK_LOG, &Block::STRIPPED_OAK_LOG),
            (
                &Item::HONEYCOMB,
                &Block::COPPER_BLOCK,
                &Block::WAXED_COPPER_BLOCK,
            ),
            (
                &Item::IRON_AXE,
                &Block::WAXED_COPPER_BLOCK,
                &Block::COPPER_BLOCK,
            ),
        ]
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_markers_guard_tool_changes_and_durability_in_both_editions()
    -> std::io::Result<()> {
        use crate::world::BUILD_MARKER_BYPASS;
        use sculith_protocol::java::server::play::SUseItemOn;

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        let java_client = java
            .client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?;
        let players = [
            (&bedrock, BlockPos::new(10, 99, 8)),
            (&java, BlockPos::new(11, 99, 8)),
        ];
        for (player, _) in players {
            server.permission_manager.set_permission(
                player.gameprofile.id,
                BUILD_MARKER_BYPASS,
                false,
            );
        }
        let mut sequence = 0;
        for (item, source, target) in tool_fixture_cases() {
            for (player, pos) in players {
                world.set_block_state(
                    &pos.down(),
                    Block::DENY.default_state.id,
                    BlockFlags::NOTIFY_ALL,
                );
                world.set_block_state(&pos, source.default_state.id, BlockFlags::NOTIFY_ALL);
                player.inventory.set_held_item(ItemStack::new(1, item));
            }
            let used = |player: &Player| {
                player.get_stat(
                    sculith_data::statistic::StatisticCategory::Used,
                    i32::from(item.id),
                )
            };
            let before = players.map(|(p, _)| used(p));
            for allowed in [false, true] {
                sequence += 1;
                queue_block_placement(
                    &bedrock,
                    &client,
                    players[0].1,
                    &bedrock.inventory.held_item(),
                );
                client.drain_world_input(&bedrock, None, Some(&world), 1);
                assert!(
                    java_client
                        .handle_use_item_on(
                            &java,
                            &SUseItemOn {
                                hand: VarInt(0),
                                position: players[1].1,
                                face: VarInt(1),
                                cursor_pos: Vector3::new(0.5, 1.0, 0.5),
                                inside_block: false,
                                is_against_world_border: false,
                                sequence: VarInt(sequence),
                            },
                            &server
                        )
                        .is_ok()
                );
                for ((player, pos), count) in players.into_iter().zip(before) {
                    assert_eq!(used(player), count + i32::from(allowed));
                    let held = player.inventory.held_item();
                    let expected = if allowed { target } else { source };
                    assert_eq!(
                        world.get_block(&pos).id,
                        expected.id,
                        "{} at {pos:?}, allowed={allowed}",
                        item.registry_key
                    );
                    if !allowed {
                        assert!(held.are_equal(&ItemStack::new(1, item)));
                        world.set_block_state(
                            &pos.down(),
                            Block::ALLOW.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    } else if item.id == Item::HONEYCOMB.id {
                        assert!(held.is_empty());
                    } else {
                        assert_eq!(held.get_damage(), 1);
                    }
                }
            }
        }
        world.players.store(Arc::default());
        java_client.close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_markers_check_the_bucket_destination_and_preserve_fluids() -> std::io::Result<()>
    {
        use crate::item::items::bucket::{BucketUse, try_pickup_fluid_at, try_place_liquid};
        use crate::world::BUILD_MARKER_BYPASS;
        use sculith_data::BlockDirection;

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        for player in [&bedrock, &java] {
            server.permission_manager.set_permission(
                player.gameprofile.id,
                BUILD_MARKER_BYPASS,
                false,
            );
        }
        let support = BlockPos::new(10, 99, 8);
        let target = BlockPos::new(11, 99, 8);
        let marker = BlockPos::new(11, 25, 8);
        world.set_block_state(
            &support,
            Block::STONE.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        let pickup = BucketUse::new(&java, sculith_util::Hand::Right);
        let place = |bucket| {
            try_place_liquid(
                &world,
                bucket,
                support,
                BlockDirection::East,
                false,
                Some(&BucketUse::new(&bedrock, sculith_util::Hand::Right)),
            )
        };
        for (bucket, state) in [
            (&Item::WATER_BUCKET, Block::WATER.default_state.id),
            (&Item::LAVA_BUCKET, Block::LAVA.default_state.id),
            (
                &Item::POWDER_SNOW_BUCKET,
                Block::POWDER_SNOW.default_state.id,
            ),
        ] {
            world.set_block_state(
                &marker,
                Block::DENY.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            assert!(place(bucket).is_none());
            assert_eq!(
                world.get_block_state_id(&target),
                Block::AIR.default_state.id
            );
            world.set_block_state(
                &marker,
                Block::ALLOW.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            assert_eq!(place(bucket), Some(target));
            assert_eq!(world.get_block_state_id(&target), state);
            world.set_block_state(
                &marker,
                Block::DENY.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            assert!(try_pickup_fluid_at(&world, target, Some(&pickup)).is_none());
            assert_eq!(world.get_block_state_id(&target), state);
            world.set_block_state(
                &marker,
                Block::ALLOW.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            assert_eq!(
                try_pickup_fluid_at(&world, target, Some(&pickup)).map(|item| item.id),
                Some(bucket.id)
            );
            assert_eq!(
                world.get_block_state_id(&target),
                Block::AIR.default_state.id
            );
        }
        world.players.store(Arc::default());
        java.client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?
            .close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mixed_placement_contenders_only_consume_the_committed_block() -> std::io::Result<()> {
        use sculith_protocol::java::server::play::SUseItemOn;

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], bedrock_client) =
            mixed_block_session(&directory).await;
        let java_client = java.client.java().unwrap();

        for (x, bedrock_paused) in [(10, true), (11, false)] {
            let target = BlockPos::new(x, 100, 8);
            let support = BlockPos::new(x, 99, 8);
            world.set_block_state(
                &support,
                Block::STONE.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            bedrock
                .inventory
                .set_held_item(ItemStack::new(2, &Item::GLASS));
            java.inventory
                .set_held_item(ItemStack::new(2, &Item::GOLD_BLOCK));

            // Both requests resolve the same air destination before the first
            // handler resumes. The second request writes while the first waits.
            let (entered, parked) = mpsc::channel();
            let (resume, release) = mpsc::channel();
            server
                .plugin_manager
                .register::<crate::plugin::block::block_place::BlockPlaceEvent, _>(
                    Arc::new(PausedBlockAction {
                        player: if bedrock_paused {
                            bedrock.gameprofile.id
                        } else {
                            java.gameprofile.id
                        },
                        target,
                        entered,
                        release: Mutex::new(release),
                    }),
                    EventPriority::Normal,
                    true,
                );
            let place_bedrock = || {
                queue_block_placement(
                    &bedrock,
                    &bedrock_client,
                    support,
                    &bedrock.inventory.held_item(),
                );
                bedrock_client.drain_world_input(&bedrock, None, Some(&world), 1);
            };
            let place_java = || {
                java_client
                    .handle_use_item_on(
                        &java,
                        &SUseItemOn {
                            hand: VarInt(0),
                            position: support,
                            face: VarInt(1),
                            cursor_pos: Vector3::new(0.5, 1.0, 0.5),
                            inside_block: false,
                            is_against_world_border: false,
                            sequence: VarInt(x),
                        },
                        &server,
                    )
                    .unwrap();
            };
            std::thread::scope(|scope| {
                let pending = scope.spawn(|| {
                    if bedrock_paused {
                        place_bedrock();
                    } else {
                        place_java();
                    }
                });
                parked.recv_timeout(Duration::from_secs(10)).unwrap();
                if bedrock_paused {
                    place_java();
                } else {
                    place_bedrock();
                }
                resume.send(()).unwrap();
                pending.join().unwrap();
            });
            let (expected, bedrock_count, java_count) = if bedrock_paused {
                (Block::GOLD_BLOCK.default_state.id, 2, 1)
            } else {
                (Block::GLASS.default_state.id, 1, 2)
            };
            assert_eq!(world.get_block_state_id(&target), expected);
            assert_eq!(bedrock.inventory.held_item().item_count, bedrock_count);
            assert_eq!(java.inventory.held_item().item_count, java_count);
        }

        world.players.store(Arc::default());
        java_client.close();
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn placement_callback_replacing_the_held_stack_invalidates_both_editions()
    -> std::io::Result<()> {
        use crate::plugin::block::block_place::BlockPlaceEvent;
        use sculith_data::BlockStateId;
        use sculith_protocol::java::server::play::SUseItemOn;

        struct ReplaceGlassStack;
        impl EventHandler<BlockPlaceEvent> for ReplaceGlassStack {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut BlockPlaceEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.block_placed == &Block::GLASS {
                        event
                            .player
                            .inventory
                            .set_held_item(ItemStack::new(4, &Item::GOLD_BLOCK));
                    }
                })
            }
        }

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], bedrock_client) =
            mixed_block_session(&directory).await;
        let java_client = java.client.java().unwrap();
        server.plugin_manager.register::<BlockPlaceEvent, _>(
            Arc::new(ReplaceGlassStack),
            EventPriority::Normal,
            true,
        );

        for (index, player) in [&bedrock, &java].into_iter().enumerate() {
            let target = BlockPos::new(10 + index as i32, 100, 8);
            let support = target.down();
            world.set_block_state(
                &support,
                Block::STONE.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            player
                .inventory
                .set_held_item(ItemStack::new(2, &Item::GLASS));
            let place = |sequence: i32| {
                if Arc::ptr_eq(player, &bedrock) {
                    queue_block_placement(
                        player,
                        &bedrock_client,
                        support,
                        &player.inventory.held_item(),
                    );
                    bedrock_client.drain_world_input(player, None, Some(&world), 1);
                } else {
                    java_client
                        .handle_use_item_on(
                            player,
                            &SUseItemOn {
                                hand: VarInt(0),
                                position: support,
                                face: VarInt(1),
                                cursor_pos: Vector3::new(0.5, 1.0, 0.5),
                                inside_block: false,
                                is_against_world_border: false,
                                sequence: VarInt(sequence),
                            },
                            &server,
                        )
                        .unwrap();
                }
            };
            place(1);
            assert_eq!(world.get_block_state_id(&target), BlockStateId::AIR);
            let held = player.inventory.held_item();
            assert_eq!((held.item, held.item_count), (&Item::GOLD_BLOCK, 4));

            place(2);
            assert_eq!(
                world.get_block_state_id(&target),
                Block::GOLD_BLOCK.default_state.id
            );
            let held = player.inventory.held_item();
            assert_eq!((held.item, held.item_count), (&Item::GOLD_BLOCK, 3));
        }

        world.players.store(Arc::default());
        java_client.close();
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn door_placement_validates_both_halves_before_consuming_the_item() -> std::io::Result<()>
    {
        use crate::plugin::block::block_place::BlockPlaceEvent;
        use sculith_data::{
            BlockStateId,
            block_properties::{DoubleBlockHalf, OakDoorLikeProperties},
        };

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], bedrock_client) =
            mixed_block_session(&directory).await;
        let java_client = java
            .client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?;
        let stone = Block::STONE.default_state.id;

        for (index, player) in [&bedrock, &java].into_iter().enumerate() {
            let x = 10 + index as i32;
            player
                .get_entity()
                .set_pos(Vector3::new(f64::from(x) + 0.5, 111.0, 10.5));
            player
                .inventory
                .set_held_item(ItemStack::new(2, &Item::OAK_DOOR));
            // The lower and upper halves straddle two sections.
            let conflicting = BlockPos::new(x, 111, 8);
            let clear = BlockPos::new(x, 111, 9);
            for target in [conflicting, clear] {
                world.set_block_state(&target.down(), stone, BlockFlags::NOTIFY_ALL);
            }

            let (entered, parked) = mpsc::channel();
            let (resume, release) = mpsc::channel();
            server.plugin_manager.register::<BlockPlaceEvent, _>(
                Arc::new(PausedBlockAction {
                    player: player.gameprofile.id,
                    target: conflicting,
                    entered,
                    release: Mutex::new(release),
                }),
                EventPriority::Normal,
                true,
            );

            let place = |target: BlockPos| {
                place_on_support_from_client(&server, player, target, target.0.z)
            };
            std::thread::scope(|scope| {
                let pending = scope.spawn(|| place(conflicting));
                assert!(parked.recv_timeout(Duration::from_secs(10)).is_ok());
                world.set_block_state(&conflicting.up(), stone, BlockFlags::NOTIFY_ALL);
                assert!(resume.send(()).is_ok());
                assert!(matches!(pending.join(), Ok(Ok(()))));
            });
            assert_eq!(world.get_block_state_id(&conflicting), BlockStateId::AIR);
            assert_eq!(world.get_block_state_id(&conflicting.up()), stone);
            assert_eq!(player.inventory.held_item().item_count, 2);

            place(clear)?;
            for (position, half) in [
                (clear, DoubleBlockHalf::Lower),
                (clear.up(), DoubleBlockHalf::Upper),
            ] {
                let state = world.get_block_state_id(&position);
                assert_eq!(state.to_block(), &Block::OAK_DOOR);
                assert_eq!(OakDoorLikeProperties::from_state_id(state).half, half);
            }
            assert_eq!(player.inventory.held_item().item_count, 1);
        }

        world.players.store(Arc::default());
        java_client.close();
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    fn place_on_support_from_client(
        server: &Arc<Server>,
        player: &Arc<Player>,
        target: BlockPos,
        sequence: i32,
    ) -> std::io::Result<()> {
        use sculith_protocol::java::server::play::SUseItemOn;

        let support = target.down();
        if let Some(client) = player.client.bedrock() {
            queue_block_placement(player, client, support, &player.inventory.held_item());
            client.drain_world_input(player, None, Some(&player.world()), 1);
        } else {
            let client = player
                .client
                .java()
                .ok_or_else(|| std::io::Error::other("Java client"))?;
            assert!(
                client
                    .handle_use_item_on(
                        player,
                        &SUseItemOn {
                            hand: VarInt(0),
                            position: support,
                            face: VarInt(1),
                            cursor_pos: Vector3::new(0.5, 1.0, 0.5),
                            inside_block: false,
                            is_against_world_border: false,
                            sequence: VarInt(sequence),
                        },
                        server
                    )
                    .is_ok()
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_markers_guard_both_bed_halves_across_chunks() -> std::io::Result<()> {
        use crate::entity::item::ItemEntity;
        use crate::world::BUILD_MARKER_BYPASS;
        use sculith_data::block_properties::{BedPart, WhiteBedLikeProperties};

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        world
            .level
            .loaded_chunks
            .entry(Vector2::new(1, 0))
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(1, 0));

        let foot = BlockPos::new(15, 100, 8);
        let head = BlockPos::new(16, 100, 8);
        let set = |pos: BlockPos, block: &Block| {
            world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
        };
        for pos in [foot, head] {
            set(pos.down(), &Block::STONE);
        }
        for (player, item, block, target, other) in [
            (&bedrock, &Item::RED_BED, &Block::RED_BED, foot, head),
            (&java, &Item::STRAW_BED, &Block::STRAW_BED, head, foot),
        ] {
            player.get_entity().set_pos(Vector3::new(14.5, 100.0, 10.5));
            player.get_entity().set_rotation(-90.0, 0.0);
            server.permission_manager.set_permission(
                player.gameprofile.id,
                BUILD_MARKER_BYPASS,
                false,
            );
            player.inventory.set_held_item(ItemStack::new(1, item));
            let drops = || {
                world
                    .entities
                    .load()
                    .iter()
                    .filter_map(|entity| {
                        let entity = entity.cast_any().downcast_ref::<ItemEntity>()?;
                        let stack = entity
                            .get_item_stack()
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        (stack.item == item).then_some(stack.item_count)
                    })
                    .collect::<Vec<_>>()
            };
            let check_air = || {
                for pos in [foot, head] {
                    assert!(world.get_block_state_id(&pos).to_state().is_air());
                    assert!(world.get_block_entity(&pos).is_none());
                }
            };
            let check_bed = || {
                for (pos, part) in [(foot, BedPart::Foot), (head, BedPart::Head)] {
                    let state = world.get_block_state_id(&pos);
                    assert_eq!(state.to_block(), block);
                    assert_eq!(WhiteBedLikeProperties::from_state_id(state).part, part);
                    let dye = world
                        .get_block_entity(&pos)
                        .and_then(|actor| actor.bedrock_block_actor_data(state))
                        .and_then(|tag| tag.get_byte("color"));
                    assert_eq!(dye, (block == &Block::RED_BED).then_some(14));
                }
            };

            // The supporting click is legal. Only the head column is protected.
            set(head.down().down(), &Block::DENY);
            place_on_support_from_client(&server, player, foot, 1)?;
            check_air();
            assert_eq!(player.inventory.held_item().item_count, 1);

            set(head.down().down().down(), &Block::DENY);
            set(head.down().down(), &Block::ALLOW);
            place_on_support_from_client(&server, player, foot, 2)?;
            check_bed();
            assert!(player.inventory.held_item().is_empty());

            set(other.down().down(), &Block::DENY);
            assert!(!player.break_block(&target));
            check_bed();
            assert!(drops().is_empty());
            set(other.down().down(), &Block::ALLOW);
            assert!(player.break_block(&target));
            check_air();
            assert_eq!(drops(), [1]);
        }
        world.players.store(Arc::default());
        if let Some(java_client) = java.client.java() {
            java_client.close();
        }
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn second_bed_half_can_veto_a_break_without_partial_drops() -> std::io::Result<()> {
        use crate::plugin::block::block_break::BlockBreakEvent;

        struct Protect(BlockPos);
        impl EventHandler<BlockBreakEvent> for Protect {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut BlockBreakEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.block_position == self.0
                        && event
                            .player
                            .as_ref()
                            .is_some_and(|p| p.gamemode.load() == GameMode::Survival)
                    {
                        event.cancelled = true;
                    }
                })
            }
        }

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        let foot = BlockPos::new(10, 100, 8);
        let head = BlockPos::new(11, 100, 8);
        for pos in [foot, head] {
            world.set_block_state(
                &pos.down(),
                Block::STONE.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
        }
        // The default operator bypass must allow both placing and breaking the bed.
        world.set_block_state(
            &head.down().down(),
            Block::DENY.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        java.get_entity().set_rotation(-90.0, 0.0);
        java.inventory
            .set_held_item(ItemStack::new(1, &Item::RED_BED));
        place_on_support_from_client(&server, &java, foot, 1)?;
        server.plugin_manager.register::<BlockBreakEvent, _>(
            Arc::new(Protect(head)),
            EventPriority::Normal,
            true,
        );
        assert!(!bedrock.break_block(&foot));
        for pos in [foot, head] {
            assert_eq!(world.get_block_state_id(&pos).to_block(), &Block::RED_BED);
        }
        bedrock.gamemode.store(GameMode::Creative);
        assert!(bedrock.break_block(&foot));
        for pos in [foot, head] {
            assert!(world.get_block_state_id(&pos).to_state().is_air());
        }
        assert!(
            !world
                .entities
                .load()
                .iter()
                .any(|entity| entity.cast_any().is::<crate::entity::item::ItemEntity>())
        );
        world.players.store(Arc::default());
        if let Some(java_client) = java.client.java() {
            java_client.close();
        }
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn door_and_flower_breaks_use_the_lower_loot_across_sections() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        let lower = BlockPos::new(9, 95, 8);
        let upper = lower.up();
        let marker = lower.down().down();
        let set = |pos, block: &Block| {
            world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_LISTENERS);
        };
        set(lower.down(), &Block::GRASS_BLOCK);
        for (player, item, block) in [
            (&bedrock, &Item::OAK_DOOR, &Block::OAK_DOOR),
            (&java, &Item::SUNFLOWER, &Block::SUNFLOWER),
            (&bedrock, &Item::SMALL_DRIPLEAF, &Block::SMALL_DRIPLEAF),
        ] {
            let wet = block == &Block::SMALL_DRIPLEAF;
            if wet {
                set(lower.down(), &Block::CLAY);
                set(lower, &Block::WATER);
                set(upper, &Block::WATER);
            }
            let original = if wet { &Block::WATER } else { &Block::AIR };
            player.get_entity().set_pos(Vector3::new(9.5, 95.0, 10.5));
            server.permission_manager.set_permission(
                player.gameprofile.id,
                crate::world::BUILD_MARKER_BYPASS,
                false,
            );
            player.inventory.set_held_item(ItemStack::new(1, item));
            set(marker, &Block::DENY);
            place_on_support_from_client(&server, player, lower, 1)?;
            assert_eq!(player.inventory.held_item().item_count, 1);
            for pos in [lower, upper] {
                assert_eq!(world.get_block_state_id(&pos), original.default_state.id);
            }
            set(marker, &Block::ALLOW);
            place_on_support_from_client(&server, player, lower, 2)?;
            assert!(player.inventory.held_item().is_empty());
            if wet {
                player
                    .inventory
                    .set_held_item(ItemStack::new(1, &Item::SHEARS));
            }
            set(marker, &Block::DENY);
            assert!(!player.break_block(&upper));
            assert_eq!(dropped_items(&world, item), 0);
            for pos in [lower, upper] {
                assert_eq!(world.get_block(&pos), block);
                assert_eq!(world.get_block_state_id(&pos).is_waterlogged(), wet);
            }
            set(marker, &Block::ALLOW);
            assert!(player.break_block(&upper));
            assert_eq!(dropped_items(&world, item), 1);
            for pos in [lower, upper] {
                assert_eq!(world.get_block_state_id(&pos), original.default_state.id);
            }
        }
        world.players.store(Arc::default());
        if let Some(client) = java.client.java() {
            client.close();
        }
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn vertical_blocks_recheck_the_other_half_after_callbacks() -> std::io::Result<()> {
        use crate::plugin::block::{block_break::BlockBreakEvent, block_place::BlockPlaceEvent};

        struct ReserveUpper;
        impl EventHandler<BlockPlaceEvent> for ReserveUpper {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut BlockPlaceEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.player.client.bedrock().is_some() {
                        event.player.world().set_block_state(
                            &event.block_position.up(),
                            Block::DENY.default_state.id,
                            BlockFlags::NOTIFY_LISTENERS,
                        );
                    }
                })
            }
        }

        struct VetoLower(BlockPos);
        impl EventHandler<BlockBreakEvent> for VetoLower {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut BlockBreakEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.block_position == self.0 {
                        event.cancelled = true;
                    }
                })
            }
        }

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        for player in [&bedrock, &java] {
            player.get_entity().set_pos(Vector3::new(9.5, 100.0, 10.5));
        }
        server.plugin_manager.register::<BlockPlaceEvent, _>(
            Arc::new(ReserveUpper),
            EventPriority::Normal,
            true,
        );
        let set = |pos, block: &Block| {
            world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
        };
        for (seq, support, reserved, item, block) in [
            (
                1,
                &Block::GRASS_BLOCK,
                &Item::SUNFLOWER,
                &Item::OAK_DOOR,
                &Block::OAK_DOOR,
            ),
            (
                2,
                &Block::CLAY,
                &Item::SMALL_DRIPLEAF,
                &Item::SMALL_DRIPLEAF,
                &Block::SMALL_DRIPLEAF,
            ),
        ] {
            let lower = BlockPos::new(8 + seq, 100, 8);
            let upper = lower.up();
            set(lower.down(), support);
            bedrock.inventory.set_held_item(ItemStack::new(1, reserved));
            place_on_support_from_client(&server, &bedrock, lower, seq)?;
            assert!(world.get_block_state(&lower).is_air());
            assert_eq!(world.get_block(&upper), &Block::DENY);
            assert_eq!(bedrock.inventory.held_item().item_count, 1);

            set(upper, &Block::AIR);
            java.inventory.set_held_item(ItemStack::new(1, item));
            place_on_support_from_client(&server, &java, lower, seq)?;
            assert!(java.inventory.held_item().is_empty());
            server.plugin_manager.register::<BlockBreakEvent, _>(
                Arc::new(VetoLower(lower)),
                EventPriority::Normal,
                true,
            );
            assert!(!java.break_block(&upper));
            assert_eq!(world.get_block(&lower), block);
            assert_eq!(world.get_block(&upper), block);
            assert_eq!(dropped_items(&world, item), 0);
        }
        world.players.store(Arc::default());
        if let Some(client) = java.client.java() {
            client.close();
        }
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    fn dropped_items(world: &World, item: &Item) -> u32 {
        use crate::entity::item::ItemEntity;
        world
            .entities
            .load()
            .iter()
            .filter_map(|entity| {
                let entity = entity.cast_any().downcast_ref::<ItemEntity>()?;
                let stack = entity
                    .get_item_stack()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (stack.item == item).then_some(u32::from(stack.item_count))
            })
            .sum()
    }

    fn spectator_chest_screen(
        server: &Server,
        world: &Arc<World>,
        viewer: &Arc<Player>,
        pos: BlockPos,
    ) -> std::io::Result<sculith_inventory::screen_handler::SharedScreenHandler> {
        use sculith_inventory::generic_container_screen_handler::GenericContainerScreenHandler;

        viewer.gamemode.store(GameMode::Spectator);
        let factory = server
            .block_registry
            .get_screen_handler_factory(world.get_block(&pos), viewer, &pos, server, world)
            .ok_or_else(|| std::io::Error::other("chest factory"))?;
        let screen = factory
            .create_screen_handler(1, viewer.inventory(), viewer.as_ref())
            .ok_or_else(|| std::io::Error::other("spectator screen"))?;
        viewer.open_container_pos.store(Some(pos));
        let handler = screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let container = handler
            .as_any()
            .downcast_ref::<GenericContainerScreenHandler>()
            .ok_or_else(|| std::io::Error::other("chest container"))?;
        assert!(container.is_spectator);
        assert_eq!(container.inventory.size(), 54);
        assert_eq!(container.inventory.get_stack(0).item, &Item::GOLD_INGOT);
        assert_eq!(container.inventory.get_stack(27).item, &Item::DIAMOND);
        assert!(viewer.can_use_screen(&*handler));
        drop(handler);
        Ok(screen)
    }

    fn verify_wet_chest_break(
        world: &Arc<World>,
        player: &Arc<Player>,
        west: BlockPos,
        east: BlockPos,
        pair: [sculith_data::BlockStateId; 2],
    ) -> std::io::Result<()> {
        use sculith_data::block_properties::{ChestLikeProperties, ChestType};
        let marker = east.down().down();
        let set = |pos: BlockPos, block: &Block| {
            world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
        };
        let kind = |pos| ChestLikeProperties::from_state_id(world.get_block_state_id(&pos)).r#type;
        // Restore the pair with water in both cells. A creative break must not
        // drain either cell, damage the tool or yield another chest.
        for (pos, state) in [west, east].into_iter().zip(pair) {
            let wet = state
                .to_block()
                .set_waterlogged(state, true)
                .ok_or_else(|| std::io::Error::other("waterlogged chest"))?;
            world.set_block_state(&pos, wet, BlockFlags::NOTIFY_LISTENERS);
        }
        player.gamemode.store(GameMode::Creative);
        set(marker, &Block::DENY);
        assert!(!player.break_block(&west));
        assert_eq!(
            (kind(west), kind(east)),
            (ChestType::Left, ChestType::Right)
        );
        assert!(
            [west, east]
                .into_iter()
                .all(|pos| world.get_block_state_id(&pos).is_waterlogged())
        );
        set(marker, &Block::ALLOW);
        assert!(player.break_block(&west));
        assert_eq!(
            world.get_block_state_id(&west),
            Block::WATER.default_state.id
        );
        assert_eq!(kind(east), ChestType::Single);
        assert!(world.get_block_state_id(&east).is_waterlogged());
        Ok(())
    }

    fn verify_chest_pair(
        server: &Arc<Server>,
        world: &Arc<World>,
        player: &Arc<Player>,
        viewer: &Arc<Player>,
        block: &Block,
        item: &'static Item,
        z: i32,
    ) -> std::io::Result<()> {
        use crate::world::BUILD_MARKER_BYPASS;
        use sculith_data::block_properties::{ChestLikeProperties, ChestType};
        let set = |pos: BlockPos, block: &Block| {
            world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
        };
        let inventory = |pos: BlockPos| {
            world
                .get_block_entity(&pos)
                .and_then(crate::block::entities::BlockEntity::get_inventory)
                .ok_or_else(|| std::io::Error::other("chest inventory"))
        };
        let west = BlockPos::new(15, 100, z);
        let east = BlockPos::new(16, 100, z);
        let marker = east.down().down();
        for user in [player, viewer] {
            user.get_entity()
                .set_pos(Vector3::new(14.5, 100.0, f64::from(z) + 2.5));
            user.get_entity().set_rotation(0.0, 0.0);
        }
        player.gamemode.store(GameMode::Survival);
        server
            .permission_manager
            .set_permission(player.gameprofile.id, BUILD_MARKER_BYPASS, false);
        set(west.down(), &Block::STONE);
        set(east.down(), &Block::STONE);
        set(east, block);
        let right = inventory(east)?;
        right.set_stack(0, ItemStack::new(3, &Item::GOLD_INGOT));
        let kind = |pos| ChestLikeProperties::from_state_id(world.get_block_state_id(&pos)).r#type;
        player.inventory.set_held_item(ItemStack::new(1, item));

        set(marker, &Block::DENY);
        place_on_support_from_client(server, player, west, 1)?;
        assert_eq!(world.get_block(&west), &Block::AIR);
        assert_eq!(kind(east), ChestType::Single);
        assert_eq!(player.inventory.held_item().item_count, 1);

        set(marker, &Block::ALLOW);
        place_on_support_from_client(server, player, west, 2)?;
        assert!(player.inventory.held_item().is_empty());
        assert_eq!(
            (kind(west), kind(east)),
            (ChestType::Left, ChestType::Right)
        );
        assert!(Arc::ptr_eq(&right, &inventory(east)?));
        let pair = [west, east].map(|pos| world.get_block_state_id(&pos));
        let left = inventory(west)?;
        left.set_stack(0, ItemStack::new(2, &Item::DIAMOND));
        let screen = spectator_chest_screen(server, world, viewer, east)?;
        let can_view = || {
            viewer.can_use_screen(
                &*screen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        };

        set(marker, &Block::DENY);
        let tool = if block == &Block::COPPER_CHEST {
            &Item::IRON_PICKAXE
        } else {
            &Item::IRON_AXE
        };
        player.inventory.set_held_item(ItemStack::new(1, tool));
        let diamonds = dropped_items(world, &Item::DIAMOND);
        assert!(!player.break_block(&west));
        assert!(can_view());
        assert_eq!(player.inventory.held_item().get_damage(), 0);
        assert_eq!(left.get_stack(0).item_count, 2);
        assert_eq!(dropped_items(world, item), 0);
        assert_eq!(dropped_items(world, &Item::DIAMOND), diamonds);

        set(marker, &Block::ALLOW);
        assert!(player.break_block(&west));
        assert!(!can_view());
        viewer.open_container_pos.store(None);
        assert_eq!(world.get_block(&west), &Block::AIR);
        assert_eq!(kind(east), ChestType::Single);
        assert_eq!(player.inventory.held_item().get_damage(), 1);
        assert!(Arc::ptr_eq(&right, &inventory(east)?));
        assert_eq!(right.get_stack(0).item_count, 3);
        assert_eq!(dropped_items(world, &Item::GOLD_INGOT), 0);
        assert_eq!(dropped_items(world, item), 1, "{}", block.name);
        assert_eq!(dropped_items(world, &Item::DIAMOND), diamonds + 2);

        verify_wet_chest_break(world, player, west, east, pair)?;
        assert_eq!(player.inventory.held_item().get_damage(), 1);
        assert_eq!(dropped_items(world, item), 1);
        assert_eq!(right.get_stack(0).item_count, 3);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_markers_guard_double_chests_across_chunks() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        world
            .level
            .loaded_chunks
            .entry(Vector2::new(1, 0))
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(1, 0));
        for (player, viewer, block, item, z) in [
            (&bedrock, &java, &Block::CHEST, &Item::CHEST, 8),
            (
                &java,
                &bedrock,
                &Block::TRAPPED_CHEST,
                &Item::TRAPPED_CHEST,
                9,
            ),
            (
                &bedrock,
                &java,
                &Block::COPPER_CHEST,
                &Item::COPPER_CHEST,
                10,
            ),
        ] {
            verify_chest_pair(&server, &world, player, viewer, block, item, z)?;
        }
        world.players.store(Arc::default());
        if let Some(java_client) = java.client.java() {
            java_client.close();
        }
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chest_link_rechecks_the_partner_after_callbacks_and_rejects_barrels()
    -> std::io::Result<()> {
        use crate::plugin::block::block_place::BlockPlaceEvent;
        use crate::world::BUILD_MARKER_BYPASS;
        use sculith_data::{
            block_properties::{ChestLikeProperties, ChestType},
            entity::EntityPose,
        };

        struct ProtectNeighbor(BlockPos);
        impl EventHandler<BlockPlaceEvent> for ProtectNeighbor {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut BlockPlaceEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    event.player.world().set_block_state(
                        &self.0,
                        Block::DENY.default_state.id,
                        BlockFlags::NOTIFY_ALL,
                    );
                })
            }
        }
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        let west = BlockPos::new(10, 100, 8);
        let east = BlockPos::new(11, 100, 8);
        let set = |pos: BlockPos, block: &Block| {
            world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
        };
        set(west.down(), &Block::STONE);
        set(east, &Block::CHEST);
        server
            .permission_manager
            .set_permission(java.gameprofile.id, BUILD_MARKER_BYPASS, false);
        server.plugin_manager.register::<BlockPlaceEvent, _>(
            Arc::new(ProtectNeighbor(east.down().down())),
            EventPriority::Normal,
            true,
        );
        java.get_entity().set_rotation(0.0, 0.0);
        java.inventory
            .set_held_item(ItemStack::new(1, &Item::CHEST));
        place_on_support_from_client(&server, &java, west, 1)?;
        assert_eq!(world.get_block(&east.down().down()), &Block::DENY);
        assert_eq!(world.get_block(&west), &Block::AIR);
        assert_eq!(java.inventory.held_item().item_count, 1);

        // A crouching placement against the floor intentionally forms no link.
        java.get_entity().set_pose(EntityPose::Crouching);
        place_on_support_from_client(&server, &java, west, 2)?;
        for pos in [west, east] {
            let state = world.get_block_state_id(&pos);
            assert_eq!(state.to_block(), &Block::CHEST);
            assert_eq!(
                ChestLikeProperties::from_state_id(state).r#type,
                ChestType::Single
            );
        }
        assert!(java.inventory.held_item().is_empty());

        // A stale double-chest half must not acquire the inventory of a barrel.
        set(east, &Block::BARREL);
        let mut linked = ChestLikeProperties::default(&Block::CHEST);
        linked.r#type = ChestType::Left;
        world.set_block_state(
            &west,
            linked.to_state_id(&Block::CHEST),
            BlockFlags::NOTIFY_LISTENERS,
        );
        bedrock.gamemode.store(GameMode::Spectator);
        assert!(
            server
                .block_registry
                .get_screen_handler_factory(&Block::CHEST, &bedrock, &west, &server, &world)
                .is_none()
        );
        let barrel = world
            .get_block_entity(&east)
            .and_then(crate::block::entities::BlockEntity::get_inventory)
            .ok_or_else(|| std::io::Error::other("barrel inventory"))?;
        barrel.set_stack(0, ItemStack::new(2, &Item::DIAMOND));
        assert!(java.break_block(&west));
        assert_eq!(world.get_block(&east), &Block::BARREL);
        assert_eq!(barrel.get_stack(0).item_count, 2);

        world.players.store(Arc::default());
        if let Some(java_client) = java.client.java() {
            java_client.close();
        }
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    fn prepare_mining_target(
        server: &Arc<Server>,
        world: &Arc<World>,
        java: &Arc<Player>,
        target: BlockPos,
        paired: bool,
    ) -> std::io::Result<BlockPos> {
        let last = if paired {
            let head = BlockPos::new(11, 100, 8);
            for pos in [target, head] {
                world.set_block_state(
                    &pos.down(),
                    Block::STONE.default_state.id,
                    BlockFlags::NOTIFY_ALL,
                );
            }
            java.get_entity().set_rotation(-90.0, 0.0);
            java.inventory
                .set_held_item(ItemStack::new(1, &Item::RED_BED));
            place_on_support_from_client(server, java, target, 1)?;
            assert_eq!(world.get_block_state_id(&head).to_block(), &Block::RED_BED);
            head
        } else {
            world.set_block_state(
                &target,
                Block::STONE.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            target
        };
        Ok(last)
    }

    async fn suspended_mining_change(paired: bool, replace_tool: bool) -> std::io::Result<()> {
        use crate::plugin::block::block_break::BlockBreakEvent;
        use crate::world::BUILD_MARKER_BYPASS;

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        let target = BlockPos::new(10, 100, 8);
        let last = prepare_mining_target(&server, &world, &java, target, paired)?;
        let actor = if paired { &java } else { &bedrock };
        let id = actor.gameprofile.id;
        world.set_block_state(
            &last.down().down(),
            Block::DENY.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        server
            .permission_manager
            .set_permission(id, BUILD_MARKER_BYPASS, true);
        actor
            .inventory
            .set_held_item(ItemStack::new(1, &Item::IRON_PICKAXE));
        let before = [target, last].map(|pos| world.get_block_state_id(&pos));
        let original = actor.inventory.held_item();
        let (entered, parked) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        server.plugin_manager.register::<BlockBreakEvent, _>(
            Arc::new(PausedBlockAction {
                player: id,
                target: last,
                entered,
                release: Mutex::new(release),
            }),
            EventPriority::Normal,
            true,
        );
        let expected = std::thread::scope(|scope| {
            let pending = scope.spawn(|| actor.break_block(&target));
            assert!(parked.recv_timeout(Duration::from_secs(10)).is_ok());
            if replace_tool {
                // A fresh pickaxe is also a different stack, even at the same damage.
                let item = if paired {
                    &Item::IRON_PICKAXE
                } else {
                    &Item::IRON_AXE
                };
                actor.inventory.set_held_item(ItemStack::new(1, item));
            } else {
                server
                    .permission_manager
                    .set_permission(id, BUILD_MARKER_BYPASS, false);
            }
            let held = actor.inventory.held_item();
            assert!(resume.send(()).is_ok());
            assert!(matches!(pending.join(), Ok(false)));
            held
        });
        assert_eq!(expected.uid != original.uid, replace_tool);
        let current = actor.inventory.held_item();
        assert_eq!(current.uid, expected.uid);
        assert_eq!(current.get_damage(), 0);
        assert!(current.are_equal(&expected));
        assert_eq!(
            [target, last].map(|pos| world.get_block_state_id(&pos)),
            before
        );
        assert!(
            !world
                .entities
                .load()
                .iter()
                .any(|entity| entity.cast_any().is::<crate::entity::item::ItemEntity>())
        );
        world.players.store(Arc::default());
        if let Some(java_client) = java.client.java() {
            java_client.close();
        }
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mining_rechecks_permission_after_final_break_hook() -> std::io::Result<()> {
        suspended_mining_change(true, false).await?;
        suspended_mining_change(false, false).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mining_rejects_a_replaced_tool_before_drops_and_wear() -> std::io::Result<()> {
        suspended_mining_change(false, true).await?;
        suspended_mining_change(true, true).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mixed_break_contenders_publish_one_drop_and_wear_one_tool() -> std::io::Result<()> {
        use crate::entity::item::ItemEntity;
        use crate::plugin::block::block_break::BlockBreakEvent;
        use sculith_data::{BlockState, BlockStateId};

        let directory = tempfile::tempdir()?;
        let (server, world, players, bedrock_client) = mixed_block_session(&directory).await;
        let stone = BlockState::from_id(Block::STONE.default_state.id);
        let drops = || {
            world
                .entities
                .load()
                .iter()
                .filter_map(|entity| {
                    let item = entity.cast_any().downcast_ref::<ItemEntity>()?;
                    let stack = item
                        .get_item_stack()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    Some((stack.item, stack.item_count))
                })
                .collect::<Vec<_>>()
        };
        for (index, loser) in [0, 1].into_iter().enumerate() {
            let target = BlockPos::new(10 + index as i32, 100, 8);
            world.set_block_state(&target, stone.id, BlockFlags::NOTIFY_ALL);
            for player in &players {
                player
                    .inventory
                    .set_held_item(ItemStack::new(1, &Item::IRON_PICKAXE));
            }
            let (entered, parked) = mpsc::channel();
            let (resume, release) = mpsc::channel();
            server.plugin_manager.register::<BlockBreakEvent, _>(
                Arc::new(PausedBlockAction {
                    player: players[loser].gameprofile.id,
                    target,
                    entered,
                    release: Mutex::new(release),
                }),
                EventPriority::Normal,
                true,
            );
            let mine = |index: usize| {
                players[index].commit_block_break(&world, &target, stone, GameMode::Survival)
            };
            std::thread::scope(|scope| {
                let pending = scope.spawn(|| mine(loser));
                assert!(parked.recv_timeout(Duration::from_secs(10)).is_ok());
                let won = mine(1 - loser);
                assert!(resume.send(()).is_ok());
                assert!(won);
                assert!(matches!(pending.join(), Ok(false)));
            });
            assert_eq!(world.get_block_state_id(&target), BlockStateId::AIR);
            assert_eq!(players[loser].inventory.held_item().get_damage(), 0);
            assert_eq!(players[1 - loser].inventory.held_item().get_damage(), 1);
            assert_eq!(drops(), vec![(&Item::COBBLESTONE, 1); index + 1]);
        }

        let target = BlockPos::new(10, 100, 8);
        world.set_block_state(
            &target,
            Block::DIAMOND_BLOCK.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        assert!(!players[0].commit_block_break(&world, &target, stone, GameMode::Survival));
        assert_eq!(
            world.get_block_state_id(&target),
            Block::DIAMOND_BLOCK.default_state.id
        );
        assert_eq!(drops(), vec![(&Item::COBBLESTONE, 1); 2]);

        world.players.store(Arc::default());
        players[1]
            .client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?
            .close();
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn incoming_hotbar_filters_can_restore_a_cancelled_packet()
    -> Result<(), Box<dyn std::error::Error>> {
        struct Filter {
            cancelled: bool,
            prior_cancellations: Arc<Mutex<Vec<bool>>>,
        }

        impl EventHandler<PacketReceivedEvent> for Filter {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut PacketReceivedEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.packet_id == SPlayerHotbar::PACKET_ID {
                        self.prior_cancellations
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(event.cancelled);
                        event.cancelled = self.cancelled;
                    }
                })
            }
        }

        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        player.set_client_loaded(true);
        player.inventory.set_selected_slot(0);
        let prior_cancellations = Arc::new(Mutex::new(Vec::new()));
        for (priority, cancelled) in [(EventPriority::High, false), (EventPriority::Low, true)] {
            server.plugin_manager.register(
                Arc::new(Filter {
                    cancelled,
                    prior_cancellations: prior_cancellations.clone(),
                }),
                priority,
                true,
            );
        }

        client.enqueue_play_input(
            &player,
            RawPacket {
                id: SPlayerHotbar::PACKET_ID,
                payload: bytes::Bytes::from_static(&[3, 0, 1]),
            },
        );
        client.drain_world_input(&player, None, Some(&world), 1);
        let selected = player.inventory.get_selected_slot();

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;

        assert_eq!(
            *prior_cancellations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [false, true]
        );
        assert_eq!(selected, 3);
        Ok(())
    }

    #[tokio::test]
    async fn world_input_epoch_discards_stale_hotbar_selection() {
        let directory = tempfile::tempdir().unwrap();
        let (_server, world, player, client) = play_input_session(&directory).await;
        player.set_client_loaded(true);
        player.inventory.set_selected_slot(0);
        let hotbar = |slot| RawPacket {
            id: SPlayerHotbar::PACKET_ID,
            payload: vec![slot, 0, 1].into(),
        };
        client.enqueue_play_input(&player, hotbar(1));
        let pending = client.activity.inbound_queue.pop().unwrap();
        let old_epoch = pending.epoch;
        *client.activity.inbound_head.lock().unwrap() = Some(pending.into());
        client.enqueue_play_input(&player, hotbar(2));

        client.begin_world_input_epoch();
        client.enqueue_play_input(&player, hotbar(3));
        assert!(client.input_is_current(NetworkStackLatency::PACKET_ID, old_epoch));

        client.drain_world_input(&player, None, Some(&world), 2);
        assert_eq!(player.inventory.get_selected_slot(), 0);
        client.drain_world_input(&player, None, Some(&world), 1);
        assert_eq!(player.inventory.get_selected_slot(), 3);
        assert!(client.activity.inbound_queue.is_empty());

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
    }

    #[tokio::test]
    async fn dimension_loading_discards_hotbar_input_until_terrain_is_ready() {
        let directory = tempfile::tempdir().unwrap();
        let (_server, world, player, client) = play_input_session(&directory).await;
        player.set_client_loaded(true);
        player.inventory.set_selected_slot(0);
        let select = |slot| {
            client.enqueue_play_input(
                &player,
                RawPacket {
                    id: SPlayerHotbar::PACKET_ID,
                    payload: vec![slot, 0, 1].into(),
                },
            );
        };

        client.expect_dimension_ack();
        select(1);
        client.set_player(player.clone());
        {
            let mut sender = player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for x in 0..5 {
                sender.mark_sent_out_of_band(Vector2::new(x, 0));
            }
        }
        assert!(client.try_queue_player_spawn(&player));
        client.clear_player();
        client.drain_world_input(&player, None, Some(&world), 1);
        assert_eq!(player.inventory.get_selected_slot(), 0);
        select(2);
        client.drain_world_input(&player, None, Some(&world), 1);
        assert_eq!(player.inventory.get_selected_slot(), 2);

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "keeps each ownership transition in one session"
    )]
    async fn pending_input_follows_a_merge_split_and_player_crossing() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, player, client) = play_content_session(&directory, "pigs").await;
        let west = Vector2::new(0, 0);
        let east = Vector2::new(32, 0);
        // Preload the bridge fixture so generation cannot interrupt an input
        // that needs to read the current terrain without blocking.
        for x in west.x..=east.x {
            world
                .level
                .loaded_chunks
                .entry(Vector2::new(x, 0))
                .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(x, 0));
        }
        let refresh = |joined| {
            let mut forced = world.forced_chunks.lock().unwrap();
            forced.clear();
            forced.extend([west, east]);
            if joined {
                forced.extend((1..east.x).map(|x| Vector2::new(x, 0)));
            }
            drop(forced);
            world.update_active_chunks();
            world.tick_chunks();
            let layout = world.region_layout.load();
            assert_eq!(layout.owner(west) == layout.owner(east), joined);
        };
        let advance = |pos| tick_region(&world, pos, Instant::now());
        let offer = |timestamp| {
            player.ping.store(0, Relaxed);
            client.send_latency_probe();
            let mut payload = Vec::new();
            NetworkStackLatency {
                timestamp,
                from_server: true,
            }
            .write(&mut payload)
            .unwrap();
            client.enqueue_play_input(
                &player,
                RawPacket {
                    id: NetworkStackLatency::PACKET_ID,
                    payload: payload.into(),
                },
            );
        };
        let check = || {
            assert!(client.activity.inbound_queue.is_empty());
            assert!(player.ping.load(Relaxed) > 0);
        };

        refresh(false);
        offer(1);
        refresh(true);
        advance(west);
        check();

        offer(2);
        refresh(false);
        advance(west);
        check();

        offer(3);
        player.get_entity().set_pos(Vector3::new(520.0, 100.0, 8.0));
        assert_eq!(client.activity.inbound_queue.len(), 1);
        let pending_during_move = {
            let _moving = client.regional_work().lock().unwrap();
            advance(east);
            client.activity.inbound_queue.len()
        };
        assert_eq!(pending_during_move, 1);
        let pending_with_lock = {
            let _draining = client.activity.inbound_head.lock().unwrap();
            advance(east);
            client.activity.inbound_queue.len()
        };
        assert_eq!(pending_with_lock, 1);
        advance(east);
        check();
        verify_personal_inventory_after_handoff(&world, &player, &client, east, west);
        verify_hotbar_selection_after_handoff(&world, &server, &player, &client, east, west);
        verify_food_finish_refreshes_index_after_handoff(
            &world, &server, &player, &client, west, east,
        );
        verify_pickup_timer_handoff(&world, &player, east, west);
        verify_item_cooldown_handoff(&world, &server, &player, &client, west, east);
        verify_mining_clock(&world, &server, &player, &client, west).await;
        verify_regional_mining_actions(&world, &server, &player, &client, west);
        verify_regional_mining_completion(&world, &player, &client, west);
        verify_regional_block_placement(&world, &player, &client, west);
        verify_attack_preparation(&world, &player, &client, west);
        verify_stationary_inputs(&world, &player, &client, west);
        verify_inline_inventory(&world, &player, &client, west);
        verify_stationary_turns(&world, &player, &client, west);
        verify_chunk_delivery_clock(&client);
        verify_grounded_walks(&world, &player, &client, west);
        verify_grounded_chunk_crossings(&world, &player, &client, west);
        verify_teleport_acknowledgement(&world, &player, &client, west);
        verify_status_effect_handoff(&world, &server, &player, [west, east], refresh);

        let waiting = Vector2::new(64, 0);
        assert!(world.region_layout.load().owner(waiting).is_none());
        offer(4);
        player
            .get_entity()
            .set_pos(Vector3::new(1032.0, 100.0, 8.0));
        // Take any former owner's work while the destination has no owner.
        advance(west);
        offer(5);
        player.start_cooldown("shield".into(), 2);
        assert_eq!(client.activity.inbound_queue.len(), 2);
        assert_eq!(player.get_item_cooldown("shield"), Some(2));

        refresh(false);
        let first = Instant::now() + TICK_PERIOD;
        tick_region(&world, waiting, first);
        check();
        assert_eq!(player.get_item_cooldown("shield"), Some(1));
        tick_region(&world, waiting, first);
        assert_eq!(player.get_item_cooldown("shield"), Some(1));
        tick_region(&world, waiting, first + TICK_PERIOD);
        assert_eq!(player.get_item_cooldown("shield"), None);

        let before_freeze = world.region_layout.load_full();
        let owner = before_freeze.owner(waiting).unwrap();
        world.invalidate_region_layout();
        offer(6);
        assert_eq!(client.activity.inbound_queue.len(), 1);

        refresh(false);
        let resumed = world.region_layout.load_full();
        assert_eq!(resumed.owner(waiting), Some(owner));
        assert!(!Arc::ptr_eq(
            before_freeze.chunks(owner).unwrap(),
            resumed.chunks(owner).unwrap()
        ));
        advance(waiting);
        check();

        let observer = Arc::new(HealthPacketObserver::default());
        server
            .plugin_manager
            .register(observer.clone(), EventPriority::Normal, true);
        client.set_player(player.clone());
        verify_superseded_teleport(&world, &server, &player, &client);
        std::thread::scope(|scope| scope.spawn(|| player.set_exhaustion(1.0)).join().unwrap());
        client.packets_seen().await;
        client.clear_player();
        assert!(observer.0.load(Relaxed));

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_and_reentrant_publishers_cannot_claim_the_last_view()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_protocol::bedrock::client::network_chunk_publisher_update::CNetworkChunkPublisherUpdate;
        use std::sync::{PoisonError, atomic::AtomicUsize};

        struct PublisherHook(AtomicUsize);
        impl EventHandler<PacketSentEvent> for PublisherHook {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut PacketSentEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if event.packet_id != CNetworkChunkPublisherUpdate::PACKET_ID {
                        return;
                    }
                    assert!(event.player.chunk_sender.try_lock().is_ok());
                    match self.0.fetch_add(1, Relaxed) {
                        0 => {
                            event.cancelled = true;
                            event
                                .extra_packets
                                .push((1, bytes::Bytes::from_static(b"only extra")));
                        }
                        1 => event.payload = bytes::Bytes::from_static(b"wrong publisher"),
                        2 => event.player.request_teleport(
                            Vector3::new(328.5, 100.0, -71.5),
                            0.0,
                            0.0,
                        ),
                        _ => {
                            event.cancelled = true;
                            event
                                .extra_packets
                                .push((event.packet_id, event.payload.clone()));
                        }
                    }
                })
            }
        }

        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        let mut receiver = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("outgoing receiver missing")?;
        let mut config = (*player.config.load_full()).clone();
        config.view_distance = std::num::NonZeroU8::new(2).ok_or("invalid radius")?;
        player.config.store(Arc::new(config));
        player.get_entity().set_pos(Vector3::new(8.5, 100.0, 8.5));
        client.set_player(player.clone());
        server.plugin_manager.register::<PacketSentEvent, _>(
            Arc::new(PublisherHook(AtomicUsize::new(0))),
            EventPriority::Normal,
            true,
        );
        let sender = || {
            player
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        crate::world::chunker::update_position(&player);
        client.packets_seen().await;
        assert!(!client.chunk_view_published());
        assert!(sender().pending_chunks.is_empty());
        assert_eq!(
            receiver.try_recv()?.data,
            super::super::frame_raw_packet(1, b"only extra").ok_or("invalid extra")?
        );

        // Rewriting the publisher into an unrelated frame cannot admit terrain either.
        crate::world::chunker::update_position(&player);
        client.packets_seen().await;
        assert!(!client.chunk_view_published());
        assert!(sender().pending_chunks.is_empty());
        let _ = receiver.try_recv()?;

        // The stationary retry triggers a nested teleport in the callback.
        for _ in 0..5 {
            player.tick(&server);
            client.packets_seen().await;
            if client.chunk_view_published() {
                break;
            }
        }
        assert!(client.chunk_view_published());
        assert_eq!(sender().pending_chunks.len(), 13);
        assert!(sender().pending_chunks.contains(&Vector2::new(20, -5)));
        let mut updates = Vec::new();
        while let Ok(packet) = receiver.try_recv() {
            if let Some((id, payload)) = super::super::split_raw_packet(&packet.data)
                && i32::from(id) == CNetworkChunkPublisherUpdate::PACKET_ID
            {
                let update = CNetworkChunkPublisherUpdate::read(&mut payload.as_ref())?;
                updates.push((update.pos_for_view, update.new_radius.0));
            }
        }
        assert_eq!(updates, [(BlockPos::new(328, 100, -72), 32)]);

        client.clear_player();
        player.clean_up_chunk_tickets(&world.level);
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bedrock_publisher_failure_retries_and_delivery_waits_for_publication()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_world::{chunk::ChunkData, cylindrical_chunk_iterator::Cylindrical};

        use std::sync::PoisonError;

        let directory = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&directory).await;

        let mut config = (*player.config.load_full()).clone();
        let radius = std::num::NonZeroU8::new(2).ok_or("invalid view radius")?;
        config.view_distance = radius;
        player.config.store(Arc::new(config));

        let origin = Vector2::new(0, 0);
        let lut_corner = Vector2::new(2, 2);
        for pos in [origin, lut_corner] {
            world
                .level
                .loaded_chunks
                .entry(pos)
                .or_insert_with(|| ChunkData::empty_sync(pos.x, pos.y));
        }

        player
            .watched_section
            .store(Cylindrical::new(origin, radius));
        client.set_player(player.clone());
        let window = super::super::TERRAIN_SEND_WINDOW_BYTES;
        // Fill the send window to keep the worker from retiring its dispatch
        // until the test has checked which columns the published view admits.
        client.pending_bytes.fetch_add(window, AcqRel);
        verify_unpublished_delivery_gating(&world, &player, &client, origin, lut_corner);
        client.pending_bytes.fetch_sub(window, AcqRel);

        // This loopback peer has no reliable channel. Once credit returns the
        // dispatch must be deferred, leaving the origin eligible for retry.
        tokio::time::timeout(Duration::from_secs(3), client.await_tasks()).await?;
        verify_deferred_retry(&player, origin, lut_corner);

        // Dropping the outbound channel causes queue_bedrock_view to fail, so
        // update_position must leave the view unpublished and enqueue nothing.
        drop(client.outgoing_packet_queue_recv.lock().await.take());
        crate::world::chunker::update_position(&player);
        assert!(!client.chunk_view_published());
        assert!(
            player
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pending_chunks
                .is_empty()
        );

        client.clear_player();
        player.clean_up_chunk_tickets(&world.level);
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    fn verify_unpublished_delivery_gating(
        world: &Arc<World>,
        player: &Arc<Player>,
        client: &Arc<BedrockClient>,
        origin: Vector2<i32>,
        lut_corner: Vector2<i32>,
    ) {
        let revision = client.begin_chunk_view();
        assert!(!client.chunk_view_published());
        let sender = || {
            player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let mut initial = sender();
        initial.enqueue_chunk(origin);
        initial.enqueue_chunk(lut_corner);
        drop(initial);

        assert!(player.tick_bedrock_chunk_delivery(world, client, None, None));
        let before = sender();
        assert!(!before.has_pending_bedrock_delivery());
        assert!(before.pending_chunks.contains(&origin));
        drop(before);

        client.publish_chunk_view(revision);
        player.tick_bedrock_chunk_delivery(world, client, None, None);
        let dispatched = sender();
        assert!(dispatched.has_pending_bedrock_delivery());
        assert!(dispatched.is_chunk_sent(&origin));
        assert!(!dispatched.is_chunk_ready(&origin));
        assert!(!dispatched.is_chunk_sent(&lut_corner));
    }

    fn verify_deferred_retry(player: &Player, origin: Vector2<i32>, lut_corner: Vector2<i32>) {
        let mut sender = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!sender.has_pending_bedrock_delivery());
        assert!(!sender.is_chunk_sent(&origin));
        assert!(sender.pending_chunks.contains(&origin));
        assert!(!sender.is_chunk_sent(&lut_corner));
        sender.reset();
    }
}
