use super::*;
use crate::{
    net::bedrock::play_input_session,
    plugin::{BoxFuture, EventHandler, EventPriority},
    server::Server,
};
use sculith_data::{
    Block,
    bedrock_packet::{UPDATE_BLOCK, UPDATE_SUB_CHUNK_BLOCKS},
    block_properties::WhiteWoolSlabLikeProperties,
};
use sculith_protocol::{
    codec::{var_uint::VarUInt, var_ulong::VarULong},
    serial::PacketRead,
};
use std::sync::atomic::AtomicUsize;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn changes() -> BlockChanges {
    let mut slab = WhiteWoolSlabLikeProperties::default(&Block::STONE_SLAB);
    slab.waterlogged = true;
    let wet = slab.to_state_id(&Block::STONE_SLAB);
    (0..129)
        .map(|index| {
            let pos = BlockPos::new(-16 + index % 16, -17, 16 + index / 16);
            let state = if index % 2 == 0 {
                Block::BRITTLE_ICE.default_state.id
            } else {
                wet
            };
            (pos, state)
        })
        .collect()
}

#[test]
fn section_updates_match_each_bedrock_palette_and_keep_water_in_the_second_layer() -> TestResult {
    let changes = changes();
    for legacy in [false, true] {
        let packets = encode_section(&changes, legacy).ok_or("failed to encode")?;
        assert_eq!(packets.len(), 2);
        for (packet, part) in packets.iter().zip(changes.chunks(128)) {
            let mut data = packet.as_ref();
            assert_eq!(VarUInt::read(&mut data)?.0, UPDATE_SUB_CHUNK_BLOCKS as u32);
            assert_eq!(BlockPos::read(&mut data)?, BlockPos::new(-16, -32, 16));
            for water in [false, true] {
                assert_eq!(VarUInt::read(&mut data)?.0 as usize, part.len());
                for &(pos, state) in part {
                    assert_eq!(BlockPos::read(&mut data)?, pos);
                    let ice = state == Block::BRITTLE_ICE.default_state.id;
                    let expected = if water && ice {
                        Block::AIR.default_state.id
                    } else if water {
                        Block::WATER.default_state.id
                    } else if ice && legacy {
                        Block::FROSTED_ICE.default_state.id
                    } else {
                        state
                    };
                    assert_eq!(
                        VarUInt::read(&mut data)?.0,
                        BlockState::to_be_network_id(expected)
                    );
                    assert_eq!(VarUInt::read(&mut data)?.0, 3);
                    assert_eq!(VarULong::read(&mut data)?.0, 0);
                    assert_eq!(VarUInt::read(&mut data)?.0, 0);
                }
            }
            assert!(data.is_empty());
        }
    }
    Ok(())
}

struct CancelBlocks(Arc<AtomicUsize>);

impl EventHandler<PacketSentEvent> for CancelBlocks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PacketSentEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.packet_id == UPDATE_BLOCK {
                self.0.fetch_add(1, Relaxed);
                event.cancelled = true;
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn section_updates_respect_packet_cancellation_and_block_actors() -> TestResult {
    use sculith_world::cylindrical_chunk_iterator::Cylindrical;

    let root = tempfile::tempdir()?;
    let (server, world, player, client) = play_input_session(&root).await;
    let mut changes = changes();
    let chunk = changes[0].0.chunk_position();
    player.watched_section.store(Cylindrical::new(
        chunk,
        std::num::NonZeroU8::new(2).ok_or("invalid view radius")?,
    ));
    client.set_player(player.clone());
    world.players.store(Arc::new(vec![player]));
    let audience = || std::iter::once(&client);
    let first = changes[0].1;
    changes[0].1 = Block::CHEST.default_state.id;
    assert!(!world.try_publish_bedrock_section(&changes, audience()));
    changes[0].1 = first;
    assert!(!world.try_publish_bedrock_section(&changes[..1], audience()));
    let before = client.pending_bytes.load(Relaxed);
    assert!(world.try_publish_bedrock_section(&changes, audience()));
    let after = client.pending_bytes.load(Relaxed);
    assert!(after > before);

    let cancelled = Arc::new(AtomicUsize::new(0));
    server.plugin_manager.register(
        Arc::new(CancelBlocks(cancelled.clone())),
        EventPriority::Normal,
        true,
    );
    assert!(!world.try_publish_bedrock_section(&changes, audience()));
    world.queue_block_updates(&changes);
    world.flush_block_updates();
    client.packets_seen().await;
    assert_eq!(cancelled.load(Relaxed), changes.len() * 2);
    // A shared frame must pass the per-recipient hook for every enqueue.
    cancelled.store(0, Relaxed);
    for layer in [Layer::Blocks, Layer::Water] {
        world.publish_bedrock_layer(&changes[..3], [&client, &client].into_iter(), layer);
    }
    client.packets_seen().await;
    assert_eq!(cancelled.load(Relaxed), 12);
    assert_eq!(client.pending_bytes.load(Relaxed), after);
    world.players.store(Arc::default());
    client.clear_player();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
