//! Java static registry tags, read by the simulation generator and the protocol encoder.

#[rustfmt::skip]
#[path = "generated/java_tags.rs"]
mod tags;

pub use tags::TABLES as NETWORK_TAGS;

/// Static registry IDs are final. Dynamic IDs are positions in the vanilla order,
/// which may differ from the order already synchronized with this connection.
pub struct NetworkTags {
    pub id: &'static str,
    pub order: &'static [&'static str],
    pub tags: &'static [(&'static str, &'static [u16])],
}
