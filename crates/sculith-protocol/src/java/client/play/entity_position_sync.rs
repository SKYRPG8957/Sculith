use crate::ClientPacket;
use crate::VarInt;
use crate::packet::MultiVersionJavaPacket;
use crate::ser::NetworkWriteExt;
use sculith_data::packet::clientbound::play::{ENTITY_POSITION_SYNC, TELEPORT_ENTITY};
use sculith_util::math::vector3::Vector3;
use sculith_util::version::JavaMinecraftVersion;

/// Updates the exact position, rotation, and velocity of an entity.
///
/// This packet is used for server-side authority over entity movement.
/// In the latest protocol versions, this replaces several older "Relative Move"
/// packets to provide more precise synchronization and reduce "rubber-banding."
///
/// Note: This packet must NOT be used for the player receiving the packet or
/// any entity the player is currently riding.
pub struct CEntityPositionSync {
    /// The Entity ID of the entity being moved.
    pub entity_id: VarInt,
    /// The absolute position of the entity in the world.
    pub position: Vector3<f64>,
    /// The current velocity (delta) of the entity, used by the client
    /// for smooth interpolation.
    pub delta: Vector3<f64>,
    /// The absolute yaw (horizontal rotation) in degrees.
    pub yaw: f32,
    /// The absolute pitch (vertical rotation) in degrees.
    pub pitch: f32,
    /// Whether the entity is currently touching the ground.
    pub on_ground: bool,
}

impl CEntityPositionSync {
    #[must_use]
    pub const fn new(
        entity_id: VarInt,
        position: Vector3<f64>,
        delta: Vector3<f64>,
        yaw: f32,
        pitch: f32,
        on_ground: bool,
    ) -> Self {
        Self {
            entity_id,
            position,
            delta,
            yaw,
            pitch,
            on_ground,
        }
    }
}

impl MultiVersionJavaPacket for CEntityPositionSync {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        if version >= JavaMinecraftVersion::V_1_21_2 {
            ENTITY_POSITION_SYNC.to_id(version)
        } else {
            TELEPORT_ENTITY.to_id(version)
        }
    }
}

struct PositionWithHead {
    movement: CEntityPositionSync,
    head_yaw: f32,
}

impl MultiVersionJavaPacket for PositionWithHead {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        CEntityPositionSync::to_id(version)
    }
}

impl ClientPacket for PositionWithHead {
    fn write_packet_data(
        &self,
        write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        self.movement.write_pose(write, *version, self.head_yaw)
    }
}

impl ClientPacket for CEntityPositionSync {
    fn write_packet_data(
        &self,
        write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        self.write_pose(write, *version, self.yaw)
    }
}

impl CEntityPositionSync {
    /// Capture an independent head angle for 26.4 and later in the same movement packet.
    #[must_use]
    pub const fn with_head_yaw(self, head_yaw: f32) -> impl ClientPacket + Sync {
        PositionWithHead {
            movement: self,
            head_yaw,
        }
    }

    fn write_pose(
        &self,
        mut write: impl std::io::Write,
        version: JavaMinecraftVersion,
        head_yaw: f32,
    ) -> Result<(), crate::ser::WritingError> {
        write.write_var_int(&self.entity_id)?;
        // Since 26.3 the position is a path. 0 is a linear path, which is just the end position.
        if version >= JavaMinecraftVersion::V_26_3 {
            write.write_var_int(&VarInt(0))?;
        }
        write.write_f64_be(self.position.x)?;
        write.write_f64_be(self.position.y)?;
        write.write_f64_be(self.position.z)?;
        if version >= JavaMinecraftVersion::V_1_21_2 {
            // The delta was replaced by the path in 26.3.
            if version < JavaMinecraftVersion::V_26_3 {
                write.write_f64_be(self.delta.x)?;
                write.write_f64_be(self.delta.y)?;
                write.write_f64_be(self.delta.z)?;
            }
            write.write_f32_be(self.yaw)?;
            write.write_f32_be(self.pitch)?;
            if version.uses_26_4_layout() {
                write.write_f32_be(head_yaw)?;
            }
        } else {
            write.write_u8((self.yaw.rem_euclid(360.0) * 256.0 / 360.0).floor() as u8)?;
            write.write_u8((self.pitch.rem_euclid(360.0) * 256.0 / 360.0).floor() as u8)?;
        }
        write.write_bool(self.on_ground)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_pose_keeps_777_body_and_uses_778_779_head_angle()
    -> Result<(), crate::ser::WritingError> {
        let movement = || {
            CEntityPositionSync::new(
                VarInt(300),
                Vector3::new(3.25, -60.0, 1.5),
                Vector3::new(4.0, 5.0, 6.0),
                70.0,
                -14.0,
                true,
            )
        };
        let independent = movement().with_head_yaw(-123.5);
        for (version, head) in [
            (JavaMinecraftVersion::V_26_3, false),
            (JavaMinecraftVersion::V_26_4, true),
            (JavaMinecraftVersion::V_26_4_1, true),
        ] {
            let mut expected = vec![0xac, 0x02, 0]; // id 300, linear position path
            for value in [3.25f64, -60.0, 1.5] {
                expected.extend_from_slice(&value.to_be_bytes());
            }
            expected.extend_from_slice(&70.0f32.to_be_bytes());
            expected.extend_from_slice(&(-14.0f32).to_be_bytes());
            let mut default_pose = expected.clone();
            if head {
                expected.extend_from_slice(&(-123.5f32).to_be_bytes());
                default_pose.extend_from_slice(&70.0f32.to_be_bytes());
            }
            expected.push(1);
            default_pose.push(1);
            let mut body = Vec::new();
            independent.write_packet_data(&mut body, &version)?;
            assert_eq!(body, expected);
            body.clear();
            movement().write_packet_data(&mut body, &version)?;
            assert_eq!(body, default_pose);
        }
        Ok(())
    }
}
