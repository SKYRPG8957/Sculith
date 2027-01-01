//! What happens to the packets of a connection while plugins look at them.

use std::{error::Error, time::Duration};

use sculith_data::packet::clientbound::play::{DISCONNECT, INITIALIZE_BORDER, SET_ENTITY_MOTION};

use super::*;
use crate::plugin::{Context, PacketNames, PluginMetadata};

/// Stands for [`OutgoingPacket::Flush`].
const FLUSH: Bytes = Bytes::new();

struct Scene {
    _folder: tempfile::TempDir,
    server: Arc<Server>,
    viewer: Arc<Player>,
    queue: UnboundedReceiver<OutgoingPacket>,
}

impl Scene {
    async fn new() -> Result<Self, Box<dyn Error>> {
        let folder = tempfile::tempdir()?;
        let server = packet_test_server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (viewer, mut queue) = packet_test_viewer(&server, &world, 1)?;
        let client = viewer.client.java().ok_or("missing viewer")?;
        client.set_player(viewer.clone());
        drop(packet_test_frames(&mut queue));
        Ok(Self {
            _folder: folder,
            server,
            viewer,
            queue,
        })
    }

    fn client(&self) -> Result<&JavaClient, &'static str> {
        self.viewer.client.java().ok_or("missing viewer")
    }

    fn observe(
        &self,
        observe: impl Fn(&Arc<Server>, &mut PacketSentEvent) + Send + Sync + 'static,
    ) {
        self.server.plugin_manager.register(
            Arc::new(ObservePacket(observe)),
            EventPriority::Normal,
            true,
        );
    }

    fn sent_so_far(&mut self) -> Vec<Bytes> {
        let mut frames = Vec::new();
        while let Ok(packet) = self.queue.try_recv() {
            match packet {
                OutgoingPacket::Data { data, .. } => frames.push(data),
                OutgoingPacket::Shared(batch) => frames.extend(batch.iter().cloned()),
                OutgoingPacket::Flush => frames.push(FLUSH),
            }
        }
        frames
    }

    async fn sent(&mut self) -> Result<Vec<Bytes>, &'static str> {
        self.client()?.packets_seen().await;
        Ok(self.sent_so_far())
    }

    async fn end(self) -> Result<(), Box<dyn Error>> {
        self.client()?.clear_player();
        self.server.shutdown().await;
        Ok(())
    }
}

fn motion(entity: i32) -> Result<Bytes, WritingError> {
    let packet = CEntityVelocity::new(VarInt(entity), Vector3::new(0.25, 0.125, 0.0));
    JavaClient::serialize_packet_for_version(&packet, CURRENT_MC_VERSION)
}

fn movement(entity: i32) -> Result<Bytes, WritingError> {
    let packet = CUpdateEntityPos::new(VarInt(entity), Vector3::new(3, -2, 1), true);
    JavaClient::serialize_packet_for_version(&packet, CURRENT_MC_VERSION)
}

/// The entity of a [`motion`] packet, `None` for every other packet.
fn moved_entity(event: &PacketSentEvent) -> Option<i32> {
    (event.packet_id == SET_ENTITY_MOTION.to_id(CURRENT_MC_VERSION))
        .then(|| event.payload.as_ref().get_var_int().ok())
        .flatten()
        .map(|id| id.0)
}

fn wait_until(ready: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Much of the game sends packets while it holds a lock of the world.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_can_use_what_the_sender_has_locked() -> Result<(), Box<dyn Error>> {
    let mut scene = Scene::new().await?;
    let world = scene.viewer.world();
    let free = Arc::new(AtomicBool::new(false));
    scene.observe({
        let (free, world) = (free.clone(), world.clone());
        move |_, _| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !free.load(Ordering::Relaxed) && Instant::now() < deadline {
                free.store(world.worldborder.try_lock().is_ok(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });
    world
        .worldborder
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .init_client(scene.client()?);

    let sent = scene.sent().await?;
    assert!(
        free.load(Ordering::Relaxed),
        "the sender still held the lock"
    );
    let border = INITIALIZE_BORDER.to_id(CURRENT_MC_VERSION);
    assert!(matches!(sent.as_slice(), [frame] if frame.as_ref().get_var_int()?.0 == border));
    scene.end().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn packets_keep_their_order_around_those_a_plugin_asked_for() -> Result<(), Box<dyn Error>> {
    let mut scene = Scene::new().await?;
    let manager = &scene.server.plugin_manager;
    let context = Context::new(
        PluginMetadata {
            name: "motion".into(),
            version: "1.0.0".into(),
            authors: Vec::new(),
            description: String::new(),
            dependencies: Vec::new(),
            permissions: Vec::new(),
        },
        scene.server.clone(),
        manager.handlers.clone(),
        manager.clone(),
        Arc::default(),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let ready = Arc::new(AtomicBool::new(false));
    let handler = Arc::new(ObservePacket({
        let (seen, ready) = (seen.clone(), ready.clone());
        move |_: &Arc<Server>, event: &mut PacketSentEvent| {
            wait_until(&ready);
            seen.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(moved_entity(event));
        }
    }));
    let names = |java: &str| PacketNames {
        java: vec![java.into()],
        bedrock: Vec::new(),
    };
    context.register_packet_event::<PacketSentEvent, _>(
        handler.clone(),
        EventPriority::Normal,
        true,
        &names("set_entity_motion"),
    )?;
    let unknown = context.register_packet_event::<PacketSentEvent, _>(
        handler,
        EventPriority::Normal,
        true,
        &names("no_such_packet"),
    );
    assert_eq!(unknown, Err("Unknown Java packet: no_such_packet".into()));

    let client = scene.client()?;
    client.try_enqueue_packet(movement(1)?);
    client.try_enqueue_packet(motion(2)?);
    client.try_enqueue_packet(movement(3)?);
    let batch = SharedJavaPackets::from([movement(4)?, movement(5)?]);
    assert!(client.try_enqueue_shared_packets(&batch));
    client.try_enqueue_packet(motion(6)?);
    client.flush_channel();
    // Nothing was ahead of the first packet, and a flush also concerns what is out already.
    assert_eq!(scene.sent_so_far(), [movement(1)?, FLUSH]);

    ready.store(true, Ordering::Release);
    assert_eq!(
        scene.sent().await?,
        [
            motion(2)?,
            movement(3)?,
            movement(4)?,
            movement(5)?,
            motion(6)?,
            FLUSH
        ]
    );
    let seen = std::mem::take(&mut *seen.lock().unwrap_or_else(PoisonError::into_inner));
    assert_eq!(seen, [Some(2), Some(6)]);
    drop(context);
    scene.end().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn packets_from_a_callback_precede_the_packet_it_is_about() -> Result<(), Box<dyn Error>> {
    let mut scene = Scene::new().await?;
    let (answer, last) = (movement(10)?, movement(30)?);
    let followup = motion(20)?;
    scene.observe(move |_, event| {
        let Some(client) = event.player.client.java() else {
            return;
        };
        match moved_entity(event) {
            Some(1) => {
                client.try_enqueue_packet(answer.clone());
                client.try_enqueue_packet(followup.clone());
            }
            Some(20) => client.try_enqueue_packet(last.clone()),
            _ => {}
        }
    });
    scene.client()?.try_enqueue_packet(motion(1)?);
    scene.client()?.try_enqueue_packet(motion(2)?);
    assert_eq!(
        scene.sent().await?,
        [
            movement(10)?,
            movement(30)?,
            motion(20)?,
            motion(1)?,
            motion(2)?
        ]
    );
    scene.end().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugins_that_answer_every_packet_do_not_run_forever() -> Result<(), Box<dyn Error>> {
    let mut scene = Scene::new().await?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    scene.observe({
        let seen = seen.clone();
        move |_, event| {
            let entity = moved_entity(event).unwrap_or_default();
            seen.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(entity);
            if let (Some(client), Ok(answer)) = (event.player.client.java(), motion(entity + 1)) {
                client.try_enqueue_packet(answer);
            }
        }
    });
    scene.client()?.try_enqueue_packet(motion(1)?);
    assert_eq!(
        scene.sent().await?,
        [motion(4)?, motion(3)?, motion(2)?, motion(1)?]
    );
    let seen = std::mem::take(&mut *seen.lock().unwrap_or_else(PoisonError::into_inner));
    assert_eq!(seen, [1, 2, 3]);
    scene.end().await
}

/// Waits forever for the first packet, and asks for the network writer from
/// inside the callback of the second one.
struct Waiting(Bytes);

impl EventHandler<PacketSentEvent> for Waiting {
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut PacketSentEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match (moved_entity(event), event.player.client.java()) {
                (Some(1), _) => std::future::pending().await,
                (Some(2), Some(client)) => client.send_packet_now(self.0.clone()).await,
                _ => {}
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_callback_does_not_wait_for_packets_behind_its_own() -> Result<(), Box<dyn Error>> {
    let mut scene = Scene::new().await?;
    let waiting = Arc::new(Waiting(movement(3)?));
    let manager = &scene.server.plugin_manager;
    manager.register(waiting, EventPriority::Normal, true);
    scene.client()?.try_enqueue_packet(motion(2)?);
    assert_eq!(scene.sent().await?, [movement(3)?, motion(2)?]);
    scene.end().await
}

/// Otherwise a plugin that hangs would also keep the kick from the player.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kick_overtakes_what_waits_for_plugins_and_releases_it() -> Result<(), Box<dyn Error>> {
    let mut scene = Scene::new().await?;
    let client = scene.client()?;
    let manager = &scene.server.plugin_manager;
    manager.register(Arc::new(Waiting(Bytes::new())), EventPriority::Normal, true);
    let pending_bytes = client.pending_bytes.load(Ordering::Relaxed);
    client.try_enqueue_packet(motion(1)?);
    client.try_enqueue_packet(motion(2)?);
    client.try_enqueue_packet_data_unobserved(movement(3)?);
    assert_eq!(manager.waiting_packets.load(Ordering::Relaxed), 2);
    assert!(client.pending_bytes.load(Ordering::Relaxed) > pending_bytes);

    client.try_kick(&TextComponent::text("Bye"));
    client.packets_seen().await;
    assert_eq!(manager.waiting_packets.load(Ordering::Relaxed), 0);
    assert!(!client.try_enqueue_packet_data(motion(4)?));
    let added_bytes = client.pending_bytes.load(Ordering::Relaxed) - pending_bytes;
    let sent = scene.sent_so_far();
    assert!(matches!(
        sent.as_slice(),
        [kick] if kick.len() == added_bytes
            && kick.as_ref().get_var_int()?.0 == DISCONNECT.to_id(CURRENT_MC_VERSION)
    ));
    scene.end().await
}

/// Recipe books, maps and terrain only count as sent if no plugin cancels them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_with_a_result_waits_for_the_packets_before_it() -> Result<(), Box<dyn Error>> {
    let mut scene = Scene::new().await?;
    let ready = Arc::new(AtomicBool::new(false));
    scene.observe({
        let ready = ready.clone();
        move |_, event| match moved_entity(event) {
            Some(1) => wait_until(&ready),
            Some(3) => event.cancelled = true,
            _ => {}
        }
    });
    let client = scene.client()?;
    client.try_enqueue_packet(motion(1)?);
    let opener = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        ready.store(true, Ordering::Release);
    });
    assert!(client.try_enqueue_filtered(motion(2)?));
    assert!(!client.try_enqueue_filtered(motion(3)?));
    assert_eq!(scene.sent().await?, [motion(1)?, motion(2)?]);
    drop(opener);
    scene.end().await
}
