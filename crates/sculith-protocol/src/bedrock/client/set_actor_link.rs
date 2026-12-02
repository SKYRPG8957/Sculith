// Last verified for v2169

use sculith_macros::packet;

use crate::{
    bedrock::client::common::ActorLink,
    serial::{PacketRead, PacketWrite},
};

/// Sent by the server to create, modify, or remove an attachment link between two entities (e.g. riding).
#[derive(PacketRead, PacketWrite)]
#[packet(sculith_data::bedrock_packet::SET_ACTOR_LINK)]
pub struct CSetActorLink {
    /// Attachment link descriptor defining the vehicle and passenger entities.
    pub link: ActorLink,
}
