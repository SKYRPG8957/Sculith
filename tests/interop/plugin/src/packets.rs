use sculith_plugin_api::{
    events::{EventData, PacketSentEvent},
    wit::sculith::plugin::{player::Player, sounds::SoundCategory},
};

// PacketSentEvent carries the recipient's wire IDs. Keep the expected
// numbers independent of the tables used by the Python wire decoder.
pub(super) struct JavaWire {
    sound: i32,
    stop_sound: i32,
    pub particles: i32,
    pub flame: u8,
    pub lava: u8,
}

pub(super) fn java_wire(player: &Player) -> Option<JavaWire> {
    match player.as_java()?.get_protocol_version() {
        777 => Some(JavaWire {
            sound: 119,
            stop_sound: 121,
            particles: 48,
            flame: 39,
            lava: 66,
        }),
        778 | 779 => Some(JavaWire {
            sound: 120,
            stop_sound: 122,
            particles: 49,
            flame: 40,
            lava: 66,
        }),
        _ => None,
    }
}

const BEDROCK_PLAY_SOUND: i32 = 86;
const BEDROCK_STOP_SOUND: i32 = 87;

const REWRITTEN: &str = "sculith:rewritten";
const PAYLOAD: &str = "sculith:payload";
const CANCELLED: &str = "sculith:cancelled";
const SENTINEL: &str = "sculith:sentinel";

pub fn on_join(player: &Player) -> bool {
    if !player.get_name().starts_with("Packet") {
        return false;
    }
    player.play_custom_sound_at(
        (0.0, -60.0, 0.0),
        "sculith:demo_tone",
        SoundCategory::Master,
        1.0,
        1.0,
    );
    for name in ["sculith:demo_tone", CANCELLED, SENTINEL] {
        player.stop_custom_sound(Some(name), None);
    }
    true
}

pub fn sent(event: &mut EventData<PacketSentEvent>) {
    if !matches!(event.packet_id, 86 | 87 | 119..=122) {
        return;
    }
    let native = event.player.as_bedrock().is_some();
    let (sound, stop) = if native {
        (BEDROCK_PLAY_SOUND, BEDROCK_STOP_SOUND)
    } else {
        let Some(wire) = java_wire(&event.player) else {
            return;
        };
        (wire.sound, wire.stop_sound)
    };
    if event.packet_id != sound && event.packet_id != stop {
        return;
    }
    let player = event.player.get_name();
    tracing::info!(%player, id=event.packet_id, bytes=event.raw_payload.len(), "PROBE_SENT");
    if !player.starts_with("Packet") {
        return;
    }
    if event.packet_id == sound {
        event.packet_id = stop;
        event.raw_payload = stop_payload(native, REWRITTEN);
        tracing::info!(player=%event.player.get_name(), "PROBE_PACKET_ID_REWRITTEN");
    } else if event.packet_id == stop {
        if event
            .raw_payload
            .windows(CANCELLED.len())
            .any(|w| w == CANCELLED.as_bytes())
        {
            event.cancelled = true;
            tracing::info!(player=%event.player.get_name(), "PROBE_PACKET_CANCELLED");
        } else if !event
            .raw_payload
            .windows(SENTINEL.len())
            .any(|w| w == SENTINEL.as_bytes())
        {
            event.raw_payload = stop_payload(native, PAYLOAD);
            tracing::info!(player=%event.player.get_name(), "PROBE_PACKET_PAYLOAD_REWRITTEN");
        }
    }
}

fn stop_payload(native: bool, name: &str) -> Vec<u8> {
    assert!(name.len() < 128);
    let mut bytes = if native { vec![] } else { vec![2] };
    bytes.push(name.len() as u8);
    bytes.extend_from_slice(name.as_bytes());
    if native {
        bytes.extend_from_slice(&[0, 0]);
    }
    bytes
}
