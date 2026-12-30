use sculith_plugin_api::events::{
    DialogClickActionEvent, EventData, EventHandler, EventPriority, PacketReceivedEvent,
    PacketSentEvent, PlayerJoinEvent,
};
use sculith_plugin_api::forms::{
    CustomFormBuilder, FormResponseEvent, ModalFormBuilder, SimpleFormBuilder,
};
use sculith_plugin_api::recipe::ShapelessRecipeBuilder;
use sculith_plugin_api::text::TextComponent;
use sculith_plugin_api::wit::sculith::plugin::java_packets::{
    CSetEntityMetadata, ClientboundPacket,
};
use sculith_plugin_api::wit::sculith::plugin::particles::Particle;
use sculith_plugin_api::wit::sculith::plugin::player::Player;
use sculith_plugin_api::wit::sculith::plugin::sounds::{Sound, SoundCategory};
use sculith_plugin_api::{
    Context, ItemStack, Plugin, PluginMetadata, Result, Server, register_plugin,
};
use std::sync::atomic::{AtomicU32, Ordering};
use std::{collections::BTreeMap, sync::Mutex};
mod models;
mod packets;
struct AudioProbe;
struct Joined;
struct Received(AtomicU32);
struct Sent;
struct DialogReplies;
struct FormReplies;
static FORMS: Mutex<BTreeMap<String, (u32, u8)>> = Mutex::new(BTreeMap::new());

const BEDROCK_LEVEL_EVENT: i32 = 25;

fn observe_particle(event: &EventData<PacketSentEvent>) {
    let (edition, particle) = match (event.packet_id, event.raw_payload.as_slice()) {
        (id @ (48 | 49), [particle, ..]) => {
            let Some(wire) = packets::java_wire(&event.player) else {
                return;
            };
            if wire.particles != id {
                return;
            }
            if *particle == wire.flame {
                ("java", "flame")
            } else if *particle == wire.lava {
                ("java", "lava")
            } else {
                return;
            }
        }
        // Bedrock encodes the signed LevelEvent IDs 0x4008 and 0x400a as zigzag VarInts.
        (BEDROCK_LEVEL_EVENT, [0x90, 0x80, 0x02, ..]) => ("bedrock", "flame"),
        (BEDROCK_LEVEL_EVENT, [0x94, 0x80, 0x02, ..]) => ("bedrock", "lava"),
        _ => return,
    };
    let name = event.player.get_name();
    if matches!(
        (edition, name.as_str(), event.player.as_bedrock().is_some()),
        ("java", "ParticleJava", false) | ("bedrock", "ParticleBedrock", true)
    ) {
        tracing::info!(player=%name, %edition, %particle, "PROBE_PARTICLE_SENT");
    }
}

fn open_form(player: &Player, stage: u8) {
    let text = TextComponent::text;
    let form = match stage {
        0 => SimpleFormBuilder::new(text("Sculith forms"), text("Select a button."))
            .button(text("Continue"), None)
            .button(text("Exit"), None)
            .build(),
        1 => ModalFormBuilder::new(text("Sculith forms"), text("Choose No."))
            .button1(text("Yes"))
            .button2(text("No"))
            .build(),
        2 => CustomFormBuilder::new(text("Sculith inputs"))
            .label(text("Input values"))
            .toggle(text("Enabled"), false)
            .slider(text("Range"), -1.0, 5.0, 0.5, 2.5)
            .dropdown(text("Selection"), vec!["A".into(), "B".into()], 1)
            .step_slider(text("Step"), vec!["One".into(), "Two".into()], 0)
            .input(text("Text"), "Hint", "가나다😀")
            .build(),
        3 => SimpleFormBuilder::new(text("Sculith forms"), text("Close this form."))
            .button(text("Unused"), None)
            .build(),
        _ => {
            if player.get_name() == "FormBedrock" {
                // Keep the client connected until all legitimate replies have been processed.
                player
                    .open_form(
                        SimpleFormBuilder::new(
                            text("Forms verified"),
                            text("The final reply arrived."),
                        )
                        .button(text("Done"), None)
                        .build(),
                    )
                    .expect("final forms acknowledgment");
            }
            tracing::info!(player=%player.get_name(), "PROBE_FORMS_COMPLETE");
            return;
        }
    };
    match player.open_form(form) {
        Ok(id) => {
            FORMS.lock().unwrap().insert(player.get_name(), (id, stage));
            let busy = player.open_form(
                SimpleFormBuilder::new(text("Busy"), text("This must not open"))
                    .button(text("Unused"), None)
                    .build(),
            );
            assert!(busy.is_err(), "second pending form accepted");
            tracing::info!(player=%player.get_name(), id, stage, "PROBE_FORM_OPENED");
        }
        Err(error) => tracing::error!(%error, "PROBE_FORM_FAILED"),
    }
}

impl EventHandler<FormResponseEvent> for FormReplies {
    fn handle(
        &self,
        _server: Server,
        event: EventData<FormResponseEvent>,
    ) -> EventData<FormResponseEvent> {
        let state = FORMS.lock().unwrap().remove(&event.player.get_name());
        let Some((id, stage)) = state else {
            return event;
        };
        assert_eq!(event.form_id, id);
        let data = event
            .response_data
            .as_deref()
            .map(|data| serde_json::from_str::<serde_json::Value>(data).unwrap());
        match stage {
            0 => assert_eq!(data, Some(serde_json::json!(0))),
            1 => assert_eq!(data, Some(serde_json::json!(false))),
            2 => assert_eq!(
                data,
                Some(serde_json::json!([null, true, 2.5, 1, 0, "가나다😀"]))
            ),
            3 => assert!(data.is_none()),
            _ => unreachable!(),
        }
        tracing::info!(player=%event.player.get_name(), stage, "PROBE_FORM_REPLY");
        open_form(&event.player, stage + 1);
        event
    }
}

impl EventHandler<DialogClickActionEvent> for DialogReplies {
    fn handle(
        &self,
        _server: Server,
        event: EventData<DialogClickActionEvent>,
    ) -> EventData<DialogClickActionEvent> {
        if models::action(&event.player, &event.id) {
            return event;
        }
        let small = include_bytes!(
            "../../../../crates/sculith-protocol/tests/fixtures/java_custom_click_small_777.bin"
        );
        let large = include_bytes!(
            "../../../../crates/sculith-protocol/tests/fixtures/java_custom_click_large_777.bin"
        );
        let case = match (event.id.as_str(), event.payload.as_deref()) {
            ("sculith:form/7/cancel", None) => "none",
            ("sculith:input/7/submit", Some(payload)) if payload == &small[24..] => "small",
            ("sculith:input/7/submit", Some(payload)) if payload == &large[25..] => "large",
            _ => return event,
        };
        tracing::info!(player=%event.player.get_name(), case=%case, "PROBE_DIALOG_REPLY");
        event
    }
}
impl EventHandler<PlayerJoinEvent> for Joined {
    fn handle(
        &self,
        _server: Server,
        event: EventData<PlayerJoinEvent>,
    ) -> EventData<PlayerJoinEvent> {
        let name = event.player.get_name();
        let protocol = event.player.as_java().map_or_else(
            || {
                event
                    .player
                    .as_bedrock()
                    .map_or(0, |p| p.get_protocol_version())
            },
            |p| p.get_protocol_version(),
        );
        tracing::info!(player=%name, protocol, "PROBE_JOIN");
        if packets::on_join(&event.player) {
            return event;
        }
        if matches!(name.as_str(), "ParticleJava" | "ParticleBedrock") {
            event.player.spawn_particles(
                Particle::Flame,
                (-1.25, -60.5, 3.875),
                1,
                (0.0, 0.0, 0.0),
                0.0,
            );
            event.player.get_world().spawn_particle(
                Particle::Lava,
                (1.125, -60.25, 4.5),
                (0.0, 0.0, 0.0),
                0.0,
                1,
            );
            tracing::info!(player=%name, "PROBE_PARTICLES_QUEUED");
            return event;
        }
        event.player.play_custom_sound_at(
            (-1.25, -60.5, 3.875),
            "sculith:demo_tone",
            SoundCategory::Master,
            2.5,
            0.75,
        );
        event
            .player
            .stop_custom_sound(Some("sculith:demo_tone"), None);
        event.player.get_world().play_custom_sound(
            "sculith:demo_tone",
            SoundCategory::Master,
            (1.125, -60.25, 4.5),
            0.625,
            1.25,
        );
        event
            .player
            .stop_custom_sound(Some("sculith:demo_tone"), None);
        if name.starts_with("Form") {
            open_form(&event.player, 0);
        }
        models::on_join(&event.player);
        event
    }
}
impl EventHandler<PacketReceivedEvent> for Received {
    fn handle(
        &self,
        _server: Server,
        event: EventData<PacketReceivedEvent>,
    ) -> EventData<PacketReceivedEvent> {
        if self.0.fetch_add(1, Ordering::Relaxed) < 12 {
            tracing::info!(player=%event.player.get_name(),id=event.packet_id,bytes=event.raw_payload.len(),"PROBE_RECEIVED");
        }
        event
    }
}
impl EventHandler<PacketSentEvent> for Sent {
    fn handle(
        &self,
        _server: Server,
        mut event: EventData<PacketSentEvent>,
    ) -> EventData<PacketSentEvent> {
        observe_particle(&event);
        packets::sent(&mut event);
        event
    }
}
impl Plugin for AudioProbe {
    fn new() -> Self {
        Self
    }
    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "sculith-wasm-audio-probe".into(),
            version: "0.0.0".into(),
            authors: vec![],
            description: "Resource dispatch interop fixture".into(),
            dependencies: vec![],
            permissions: vec![],
        }
    }
    fn on_load(&self, ctx: Context) -> Result<()> {
        // plugin_catalog loads the probe with two different Java codecs already in play.
        let server = ctx.get_server();
        let mut catalog = false;
        for player in server.get_all_players() {
            if matches!(
                player.get_name().as_str(),
                "Native7771" | "Native7781" | "Native7791"
            ) && let Some(java) = player.as_java()
            {
                java.send_packet(&ClientboundPacket::CSetEntityMetadata(CSetEntityMetadata {
                    entity_id: player.as_entity().get_id().cast_signed(),
                    metadata: vec![0, 0, 0x40, 0xff],
                }));
                player.play_sound_at(
                    (-1.25, -60.5, 3.875),
                    Sound::EntityExperienceOrbPickup,
                    SoundCategory::Master,
                    2.5,
                    0.75,
                );
                player.stop_sound(Some(Sound::EntityExperienceOrbPickup), None);
                catalog = true;
            }
        }
        if catalog {
            let output = ItemStack::new("minecraft:diamond", 2);
            output.set_custom_name(Some(TextComponent::text("Festival token")));
            output.add_lore(TextComponent::text("Round seven"));
            ShapelessRecipeBuilder::new("sculith_probe:festival_token", output)
                .ingredient("minecraft:nether_star")
                .register_to_server(&server)
                .map_err(|error| error.to_string())?;
        }
        ctx.register_event_handler::<sculith_plugin_api::events::EntitySpawnEvent, _>(
            models::Spawned,
            EventPriority::Normal,
            true,
        )?;
        ctx.register_event_handler::<FormResponseEvent, _>(
            FormReplies,
            EventPriority::Normal,
            true,
        )?;
        ctx.register_event_handler::<DialogClickActionEvent, _>(
            DialogReplies,
            EventPriority::Normal,
            true,
        )?;
        ctx.register_event_handler::<PlayerJoinEvent, _>(Joined, EventPriority::Normal, true)?;
        ctx.register_event_handler::<PacketReceivedEvent, _>(
            Received(AtomicU32::new(0)),
            EventPriority::Lowest,
            true,
        )?;
        ctx.register_event_handler::<PacketSentEvent, _>(Sent, EventPriority::Lowest, true)?;
        tracing::info!("PROBE_LOADED");
        Ok(())
    }
}
register_plugin!(AudioProbe);
