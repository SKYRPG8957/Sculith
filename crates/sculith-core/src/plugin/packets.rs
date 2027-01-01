//! Handlers that only need some packet types.

use std::{future::ready, sync::Arc};

use sculith_data::{
    bedrock_packet::packet_name,
    packet::{PacketId, clientbound, serverbound},
};
use sculith_util::version::JavaMinecraftVersion;

use crate::{
    entity::player::Player,
    net::ClientPlatform,
    plugin::{
        BoxFuture, DynEventHandler, EventHandler, EventPriority, Payload, TypedEventHandler,
        server::packet::{PacketReceivedEvent, PacketSentEvent},
    },
    server::Server,
};

/// The packet types that a handler needs. It gets no packets of an edition without names.
#[derive(Clone, Debug, Default)]
pub struct PacketNames {
    /// Vanilla names, such as `system_chat`.
    pub java: Vec<String>,
    /// Names of the Bedrock protocol, such as `Text`.
    pub bedrock: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Java26_3,
    Java26_4,
    Bedrock,
}

/// A packet ID together with the protocol it belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketType {
    layout: Layout,
    id: i32,
}

impl PacketType {
    /// Translation plugins see the 26.3 layout for every older client.
    #[must_use]
    pub const fn java(version: JavaMinecraftVersion, id: i32) -> Self {
        let layout = if version.native_codec().uses_26_4_layout() {
            Layout::Java26_4
        } else {
            Layout::Java26_3
        };
        Self { layout, id }
    }

    #[must_use]
    pub const fn bedrock(id: i32) -> Self {
        Self {
            layout: Layout::Bedrock,
            id,
        }
    }

    fn of(player: &Player, id: i32) -> Self {
        match player.client.as_ref() {
            ClientPlatform::Java(client) => Self::java(client.version.load(), id),
            ClientPlatform::Bedrock(_) => Self::bedrock(id),
        }
    }
}

/// An event about one packet.
pub trait PacketEvent: Payload {
    /// The ID of a Java packet that travels in the direction of this event.
    fn java_packet(name: &str) -> Option<PacketId>;

    fn packet_type(&self) -> PacketType;
}

impl PacketEvent for PacketSentEvent {
    fn java_packet(name: &str) -> Option<PacketId> {
        clientbound::play::by_name(name)
    }

    fn packet_type(&self) -> PacketType {
        PacketType::of(&self.player, self.packet_id)
    }
}

impl PacketEvent for PacketReceivedEvent {
    fn java_packet(name: &str) -> Option<PacketId> {
        serverbound::play::by_name(name)
    }

    fn packet_type(&self) -> PacketType {
        PacketType::of(&self.player, self.packet_id)
    }
}

/// One bit per packet ID. The highest known ID is 360.
const WORDS: usize = 8;

/// The packet types of one handler for every protocol.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PacketFilter([[u64; WORDS]; 3]);

impl PacketFilter {
    fn new<E: PacketEvent>(names: &PacketNames) -> Result<Self, String> {
        let mut filter = Self::default();
        for name in &names.java {
            let packet = E::java_packet(name.strip_prefix("minecraft:").unwrap_or(name))
                .ok_or_else(|| format!("Unknown Java packet: {name}"))?;
            for (layout, version) in [
                (Layout::Java26_3, JavaMinecraftVersion::V_26_3),
                (Layout::Java26_4, JavaMinecraftVersion::V_26_4),
            ] {
                filter.insert(PacketType {
                    layout,
                    id: packet.to_id(version),
                });
            }
        }
        for name in &names.bedrock {
            let id =
                bedrock_packet(name).ok_or_else(|| format!("Unknown Bedrock packet: {name}"))?;
            filter.insert(PacketType::bedrock(id));
        }
        Ok(filter)
    }

    fn position(packet: PacketType) -> Option<(usize, u64)> {
        // A packet that only one Java version has uses a negative ID for the other.
        let id = usize::try_from(packet.id).ok()?;
        (id < WORDS * 64).then_some((id / 64, 1 << (id % 64)))
    }

    fn insert(&mut self, packet: PacketType) {
        if let Some((word, bit)) = Self::position(packet) {
            self.0[packet.layout as usize][word] |= bit;
        }
    }

    #[must_use]
    pub fn contains(&self, packet: PacketType) -> bool {
        Self::position(packet)
            .is_some_and(|(word, bit)| self.0[packet.layout as usize][word] & bit != 0)
    }
}

impl dyn DynEventHandler {
    pub(crate) fn needs_packet(&self, packet: PacketType) -> bool {
        self.packets()
            .is_none_or(|packets| packets.contains(packet))
    }
}

/// Accepts `Text`, `TextPacket` and `text` alike.
fn bedrock_packet(name: &str) -> Option<i32> {
    let plain = |name: &str| name.replace('_', "").to_ascii_lowercase();
    let wanted = plain(name);
    let wanted = wanted.strip_suffix("packet").unwrap_or(&wanted);
    (0..(WORDS * 64) as i32).find(|&id| packet_name(id).is_some_and(|known| plain(known) == wanted))
}

/// Calls a handler only for the packet types it asked for.
pub(super) struct PacketEventHandler<E, H>
where
    E: PacketEvent + 'static,
    H: EventHandler<E>,
{
    handler: TypedEventHandler<E, H>,
    packets: PacketFilter,
}

impl<E, H> PacketEventHandler<E, H>
where
    E: PacketEvent + 'static,
    H: EventHandler<E>,
{
    pub(super) fn new(
        handler: TypedEventHandler<E, H>,
        packets: &PacketNames,
    ) -> Result<Self, String> {
        Ok(Self {
            handler,
            packets: PacketFilter::new::<E>(packets)?,
        })
    }

    /// Asked again for every handler, because one before it can change the packet type.
    fn wants(&self, event: &(dyn Payload + Send + Sync)) -> bool {
        <dyn Payload>::downcast_ref::<E>(event)
            .is_some_and(|event| self.packets.contains(event.packet_type()))
    }
}

impl<E, H> DynEventHandler for PacketEventHandler<E, H>
where
    E: PacketEvent + 'static,
    H: EventHandler<E>,
{
    fn handle_dyn<'a>(
        &'a self,
        server: &'a Arc<Server>,
        event: &'a (dyn Payload + Send + Sync),
    ) -> BoxFuture<'a, ()> {
        if self.wants(event) {
            self.handler.handle_dyn(server, event)
        } else {
            Box::pin(ready(()))
        }
    }

    fn handle_blocking_dyn<'a>(
        &'a self,
        server: &'a Arc<Server>,
        event: &'a mut (dyn Payload + Send + Sync),
    ) -> BoxFuture<'a, ()> {
        if self.wants(event) {
            self.handler.handle_blocking_dyn(server, event)
        } else {
            Box::pin(ready(()))
        }
    }

    fn is_blocking(&self) -> bool {
        self.handler.is_blocking()
    }

    fn get_priority(&self) -> &EventPriority {
        self.handler.get_priority()
    }

    fn source(&self) -> Option<&str> {
        self.handler.source()
    }

    fn packets(&self) -> Option<&PacketFilter> {
        Some(&self.packets)
    }

    fn is_caller(&self) -> bool {
        self.handler.is_caller()
    }

    fn is_serialized(&self) -> bool {
        self.handler.is_serialized()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(java: &[&str], bedrock: &[&str]) -> PacketNames {
        let owned = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect();
        PacketNames {
            java: owned(java),
            bedrock: owned(bedrock),
        }
    }

    #[test]
    fn a_filter_knows_the_id_of_a_packet_in_every_protocol() -> Result<(), String> {
        let filter = PacketFilter::new::<PacketSentEvent>(&names(
            &["minecraft:system_chat", "debug/block_value"],
            &["Text", "move_player", "SetTimePacket"],
        ))?;
        let chat = clientbound::play::SYSTEM_CHAT;
        for version in [
            JavaMinecraftVersion::V_26_3,
            JavaMinecraftVersion::V_26_4,
            JavaMinecraftVersion::V_26_4_1,
        ] {
            let id = chat.to_id(version);
            assert!(filter.contains(PacketType::java(version, id)));
            assert!(!filter.contains(PacketType::java(version, id + 1)));
        }
        // The same number means another packet in the other layout.
        assert_ne!(
            chat.to_id(JavaMinecraftVersion::V_26_3),
            chat.to_id(JavaMinecraftVersion::V_26_4)
        );
        let old = JavaMinecraftVersion::V_1_21_4;
        assert!(filter.contains(PacketType::java(
            old,
            chat.to_id(JavaMinecraftVersion::V_26_3)
        )));
        for id in [9, 10, 19] {
            assert!(filter.contains(PacketType::bedrock(id)));
        }
        for id in [-1, 0, 8, 360, 511, 512, i32::MAX] {
            assert!(!filter.contains(PacketType::bedrock(id)));
        }
        Ok(())
    }

    #[test]
    fn a_filter_rejects_names_that_no_packet_has() {
        let received = PacketFilter::new::<PacketReceivedEvent>;
        assert!(received(&names(&["chat"], &[])).is_ok());
        assert_eq!(
            received(&names(&["system_chat"], &[])),
            Err("Unknown Java packet: system_chat".to_owned())
        );
        assert_eq!(
            received(&names(&[], &["Texts"])),
            Err("Unknown Bedrock packet: Texts".to_owned())
        );
    }
}
