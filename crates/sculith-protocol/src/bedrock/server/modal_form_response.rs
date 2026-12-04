use crate::codec::var_uint::VarUInt;
use crate::serial::{PacketRead, PacketReadSlice};
use sculith_macros::packet;
use std::borrow::Cow;

/// The client's screen is temporarily unavailable to show this form.
pub const FORM_CANCEL_USER_BUSY: u8 = 1;

/// Sent by the client in response to a server-sent modal form dialog.
#[derive(Debug, PacketRead, PacketReadSlice)]
#[packet(sculith_data::bedrock_packet::MODAL_FORM_RESPONSE)]
pub struct SModalFormResponse<'a> {
    /// Form ID corresponding to the request sent by the server.
    pub form_id: VarUInt,
    /// JSON encoded form response data (inputs, selected buttons), or None if cancelled.
    pub json_response: Option<Cow<'a, str>>,

    /// Optional cancellation reason code if the form was dismissed without submission.
    pub form_cancel_reason: Option<u8>,
}
