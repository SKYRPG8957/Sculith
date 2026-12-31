#[allow(clippy::wildcard_imports)]
use super::*;
use sculith_protocol::java::client::play::CMoveVehicle;

impl JavaClient {
    pub fn handle_move_vehicle(&self, player: &Arc<Player>, packet: &SMoveVehicle) {
        // A movement packet was received this tick — tracked for SClientTickEnd zeroing.
        self.received_movement_this_tick
            .store(true, Ordering::Relaxed);
        if let Some(vehicle) = player.controlled_vehicle() {
            let position = Vector3::new(packet.x, packet.y, packet.z);
            let base = vehicle.get_entity();
            // Values which are not finite disconnect the player below.
            if [position.x, position.y, position.z]
                .into_iter()
                .all(f64::is_finite)
                && !player.admits_vehicle_step(base, position)
            {
                let current = base.pos.load();
                self.try_send_packet(&CMoveVehicle::new(
                    current.x,
                    current.y,
                    current.z,
                    base.yaw.load(),
                    base.pitch.load(),
                ));
                return;
            }
            player.apply_client_vehicle_move(
                vehicle.as_ref(),
                position,
                packet.yaw,
                packet.pitch,
                packet.on_ground,
            );
        }
    }
}
