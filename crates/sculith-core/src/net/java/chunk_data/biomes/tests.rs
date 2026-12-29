use super::*;
use crate::{
    content::Content,
    net::{
        ClientPlatform, GameProfile, PacketRateLimiter, PlayerConfig,
        chunk_sender::{ChunkSender, PreparedBatch, PreparedChunk},
        java::{
            JavaClient, OutgoingPacket, PendingConnection,
            chunk_data::{CChunkData, resend_to},
        },
    },
};
use bytes::Bytes;
use sculith_data::registry::RegistryEntryData;
use sculith_protocol::java::client::play::{CChunkBatchEnd, CChunkBatchStart, CChunksBiomes};
use sculith_protocol::{ConnectionState, MultiVersionJavaPacket, ser::NetworkReadExt};
use sculith_util::version::JavaMinecraftVersion::{V_1_21_11, V_26_3, V_26_4, V_26_4_1};
use sculith_util::{arc_cell::ArcCell, math::vector2::Vector2, shard_map::ShardMap};
use sculith_world::chunk::ChunkData;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const ICE: u8 = Biome::ICE_CAVES.id;
const FROZEN: u8 = Biome::FROZEN_OCEAN.id;

fn negotiated(
    version: JavaMinecraftVersion,
    custom_count: usize,
    override_at: Option<usize>,
    known_core: bool,
) -> TestResult<BiomeRegistry> {
    let mut synced = Registry::get_synced(V_26_3);
    synced.retain(|reg| reg.registry_id == "minecraft:worldgen/biome");
    let entries = &mut synced.first_mut().ok_or("missing biomes")?.registry_entries;
    assert_eq!(entries.len(), 67);
    for index in 0..custom_count {
        entries.push(RegistryEntryData {
            entry_id: if override_at == Some(index) {
                "minecraft:ice_caves".into()
            } else {
                format!("test:custom_{index}")
            },
            data: Some(Box::new([10, 0])),
        });
    }
    let version = version.native_codec();
    sculith_data::java_network::prepare(&mut synced, version, known_core);
    Ok(BiomeRegistry::from_synced(version, &synced))
}

#[test]
fn login_uses_the_advertised_order_and_registry_size() -> TestResult {
    assert_eq!(ICE, 67);
    for version in [V_26_4, V_26_4_1] {
        for known in [false, true] {
            assert_eq!(
                negotiated(version, 0, None, known)?,
                BiomeRegistry::vanilla(version)
            );
            for (extra, override_at, ice_caves_id, direct_bits) in [
                (1, None, 68, 7),
                (60, None, 127, 7),
                (61, None, 128, 8),
                (62, Some(1), 68, 8),
                (189, None, 256, 9),
            ] {
                assert_eq!(
                    negotiated(version, extra, override_at, known)?,
                    BiomeRegistry {
                        ice_caves_id,
                        direct_bits
                    }
                );
            }
        }
    }
    for version in [V_26_3, V_1_21_11] {
        assert_eq!(
            negotiated(version, 0, None, false)?,
            BiomeRegistry::vanilla(V_26_3)
        );
        assert_eq!(
            negotiated(version, 62, Some(1), true)?,
            BiomeRegistry {
                ice_caves_id: i32::from(FROZEN),
                direct_bits: 8
            }
        );
    }
    assert_eq!(
        BiomeRegistry::from_synced(V_26_4_1, &[]),
        BiomeRegistry::vanilla(V_26_3)
    );
    Ok(())
}

// Decode the actual network order, including the unused high bits of each long.
fn check_wire(
    palette: &BiomePalette,
    registry: BiomeRegistry,
    version: JavaMinecraftVersion,
    expected_width: u8,
) -> TestResult {
    let mut bytes = Vec::new();
    let longs = registry.write(palette, &mut bytes, version)?;
    let mut data = bytes.as_slice();
    assert_eq!(
        read_section(&mut data, palette, registry, expected_width)?,
        longs
    );
    assert!(data.is_empty());
    Ok(())
}

fn read_section(
    data: &mut &[u8],
    palette: &BiomePalette,
    registry: BiomeRegistry,
    expected_width: u8,
) -> TestResult<usize> {
    let width = data.get_u8()?;
    assert_eq!(width, expected_width);
    let mut entries = Vec::new();
    if width == 0 {
        entries.push(data.get_var_int()?.0);
    } else if width <= 3 {
        let count = data.get_var_int()?.0;
        assert!((2..=(1 << width)).contains(&count));
        for _ in 0..count {
            let id = data.get_var_int()?.0;
            assert!(!entries.contains(&id), "duplicate palette entry");
            entries.push(id);
        }
    }
    let before_words = data.len();
    let mut expected = palette.iter();
    let mask = (1u64 << width) - 1;
    let cells_per_long = 64 / usize::from(width.max(1));
    for start in (0..64).step_by(cells_per_long) {
        let mut word = if width == 0 { 0 } else { data.get_u64_be()? };
        for _ in start..(start + cells_per_long).min(64) {
            let value = word & mask;
            let actual = if entries.is_empty() {
                i32::try_from(value)?
            } else {
                *entries
                    .get(usize::try_from(value)?)
                    .ok_or("bad palette index")?
            };
            let id = expected.next().ok_or("missing cell")?;
            let wanted = if id == ICE {
                registry.ice_caves_id
            } else {
                i32::from(id)
            };
            assert_eq!(actual, wanted);
            word >>= width;
        }
        assert_eq!(word, 0);
    }
    assert!(expected.next().is_none());
    Ok((before_words - data.len()) / 8)
}

fn direct_palette(background: u8) -> BiomePalette {
    let mut palette = BiomePalette::Homogeneous(background);
    for id in 0u8..8 {
        let index = usize::from(id) * 9;
        palette.set(index % 4, index / 16, (index / 4) % 4, id);
    }
    palette
}

#[test]
fn single_indirect_and_direct_use_the_same_negotiated_ids() -> TestResult {
    let single = BiomePalette::Homogeneous(ICE);
    let mut indirect = single.clone();
    indirect.set(1, 0, 0, Biome::PLAINS.id);
    let direct = direct_palette(ICE);
    let unchanged = direct_palette(8);
    for (version, custom_count, width) in [
        (V_26_3, 0, 7),
        (V_26_3, 62, 8),
        (V_26_4, 0, 7),
        (V_26_4_1, 1, 7),
        (V_26_4, 61, 8),
        (V_26_4_1, 189, 9),
    ] {
        let registry = negotiated(version, custom_count, None, true)?;
        check_wire(&single, registry, version, 0)?;
        check_wire(&indirect, registry, version, 1)?;
        check_wire(&direct, registry, version, width)?;
        check_wire(&unchanged, registry, version, width)?;
    }
    assert_eq!(direct.get(1, 0, 0), ICE);
    Ok(())
}

#[test]
fn old_client_merges_frozen_ocean_without_mutating_the_world() -> TestResult {
    let mut mixed = BiomePalette::Homogeneous(ICE);
    mixed.set(2, 1, 0, FROZEN);
    let mut boundary = direct_palette(ICE);
    boundary.set(0, 0, 0, FROZEN);
    for (version, mixed_width, boundary_width) in [(V_26_3, 0, 3), (V_26_4_1, 1, 7)] {
        let registry = BiomeRegistry::vanilla(version);
        check_wire(&mixed, registry, version, mixed_width)?;
        check_wire(&boundary, registry, version, boundary_width)?;
    }
    assert_eq!(mixed.get(0, 0, 0), ICE);
    assert_eq!(mixed.get(2, 1, 0), FROZEN);
    Ok(())
}

fn session(version: JavaMinecraftVersion, registry: BiomeRegistry) -> JavaClient {
    let mut pending = PendingConnection::from_transport(
        Box::new(tokio::io::empty()),
        Box::new(tokio::io::sink()),
        std::net::SocketAddr::from(([127, 0, 0, 1], 25565)),
        0,
        PacketRateLimiter::new(false, 0.0, 0.0),
        std::sync::Weak::new(),
    );
    pending.version.store(version);
    pending.biome_registry = Some(registry);
    pending.connection_state.store(ConnectionState::Play);
    JavaClient::from_pending(
        pending,
        GameProfile {
            id: uuid::Uuid::nil(),
            name: "BiomeViewer".into(),
            properties: ArcCell::from_pointee(Vec::new()),
            profile_actions: None,
        },
        PlayerConfig::default(),
    )
}

fn queued(client: &mut JavaClient) -> TestResult<Bytes> {
    let queue = client
        .outgoing_packet_queue_recv
        .as_mut()
        .ok_or("missing queue")?;
    let OutgoingPacket::Data { data, .. } = queue.try_recv()? else {
        return Err("expected a data frame".into());
    };
    Ok(data)
}

fn fixture() -> TestResult<PreparedBatch> {
    let chunk = ChunkData::empty_sync(0, 0);
    let mut sections = chunk
        .section
        .biome_sections
        .write()
        .map_err(|_| "biome lock")?;
    sections[0] = BiomePalette::Homogeneous(ICE);
    sections[1] = direct_palette(ICE);
    sections[2] = BiomePalette::Homogeneous(ICE);
    sections[2].set(1, 0, 0, FROZEN);
    drop(sections);
    Ok(PreparedBatch {
        chunks: vec![PreparedChunk {
            position: Vector2::new(0, 0),
            chunk,
        }],
        epoch_snapshot: 0,
        target_version: V_26_4_1,
    })
}

fn check_column(
    mut frame: &[u8],
    version: JavaMinecraftVersion,
    registry: BiomeRegistry,
) -> TestResult {
    assert_eq!(frame.get_var_int()?.0, CChunkData::to_id(version));
    assert_eq!(frame.get_i32_be()?, 0);
    assert_eq!(frame.get_i32_be()?, 0);
    for _ in 0..frame.get_var_int()?.0 {
        frame.get_var_int()?;
        for _ in 0..frame.get_var_int()?.0 {
            frame.get_i64_be()?;
        }
    }
    assert!(frame.get_var_int()?.0 > 0);
    for bits in [0, registry.direct_bits] {
        assert_eq!(frame.get_i16_be()?, 0);
        assert_eq!(frame.get_i16_be()?, 0);
        assert_eq!(frame.get_u8()?, 0);
        assert_eq!(frame.get_var_int()?.0, 0);
        assert_eq!(frame.get_u8()?, bits);
        if bits == 0 {
            assert_eq!(frame.get_var_int()?.0, registry.ice_caves_id);
        }
    }
    Ok(())
}

fn check_biome_update(
    mut frame: &[u8],
    chunk: &ChunkData,
    version: JavaMinecraftVersion,
    registry: BiomeRegistry,
) -> TestResult {
    assert_eq!(frame.get_var_int()?.0, CChunksBiomes::to_id(version));
    assert_eq!(frame.get_var_int()?.0, 1);
    assert_eq!(frame.get_i32_be()?, chunk.z);
    assert_eq!(frame.get_i32_be()?, chunk.x);
    let length = usize::try_from(frame.get_var_int()?.0)?;
    assert_eq!(length, frame.len());
    let sections = chunk
        .section
        .biome_sections
        .read()
        .map_err(|_| "biome lock")?;
    for (index, palette) in sections.iter().enumerate() {
        let width = match index {
            1 => registry.direct_bits,
            2 => u8::from(registry.ice_caves_id != i32::from(FROZEN)),
            _ => 0,
        };
        read_section(&mut frame, palette, registry, width)?;
    }
    assert!(frame.is_empty());
    Ok(())
}

#[tokio::test]
async fn terrain_cache_and_fillbiome_resends_follow_each_login() -> TestResult {
    let mut batch = fixture()?;
    let chunk = &batch.chunks[0].chunk;
    let content = Content::default();
    let cache = ShardMap::new();
    let cases = [
        (V_26_4, negotiated(V_26_4, 0, None, true)?),
        (V_26_4_1, negotiated(V_26_4_1, 0, None, false)?),
        (V_26_4_1, negotiated(V_26_4_1, 1, None, true)?),
        (V_26_4_1, negotiated(V_26_4_1, 62, Some(1), false)?),
        (V_26_3, negotiated(V_26_3, 0, None, true)?),
        (V_1_21_11, negotiated(V_1_21_11, 0, None, true)?),
        (V_26_4, negotiated(V_26_4, 0, None, true)?),
    ];
    let mut clients = cases.map(|(version, registry)| session(version, registry));
    resend_to(clients.iter(), chunk, &content);
    let mut frames = Vec::new();
    for ((version, registry), client) in cases.into_iter().zip(&mut clients) {
        batch.target_version = version;
        let projection = client.biome_registry(version);
        assert_eq!(projection, registry);
        let direct =
            JavaClient::encode_chunk_frame(chunk, version.native_codec(), &content, projection)
                .ok_or("direct encoding failed")?;
        check_column(&direct, version.native_codec(), registry)?;
        let encoded = ChunkSender::encode_current_batch_shared(
            &batch,
            &cache,
            projection,
            Some(&content),
            || true,
        )
        .ok_or("stale batch")?;
        let cached = encoded
            .first()
            .ok_or("missing terrain column")?
            .payload
            .clone();
        let resend = queued(client)?;
        assert_eq!(cached, direct);
        if version.is_native() {
            check_biome_update(&resend, chunk, version, registry)?;
            assert!(resend.len() < direct.len());
        } else {
            assert_eq!(resend, direct);
        }
        assert_eq!(client.queued_packets_for_test(), Some(0));
        frames.push((cached, resend));
    }
    // The two patch versions and known-pack choices use identical terrain bytes.
    assert!(std::ptr::eq(frames[0].0.as_ptr(), frames[1].0.as_ptr()));
    assert!(std::ptr::eq(frames[0].1.as_ptr(), frames[1].1.as_ptr()));
    assert!(std::ptr::eq(frames[0].1.as_ptr(), frames[6].1.as_ptr()));
    assert!(std::ptr::eq(frames[4].0.as_ptr(), frames[5].0.as_ptr()));
    assert_ne!(frames[4].1, frames[5].1);
    assert_ne!(frames[1].1, frames[2].1);
    assert_ne!(frames[2].1, frames[3].1);
    assert_ne!(frames[1].0, frames[2].0);
    assert_ne!(frames[2].0, frames[3].0);
    Ok(())
}

#[tokio::test]
async fn unshared_sender_reprojects_vanilla_frames_before_commit() -> TestResult {
    let batch = fixture()?;
    let version = batch.target_version;
    let registry = negotiated(version, 61, None, true)?;
    let mut recipient = ClientPlatform::Java(session(version, registry));
    let encoded = ChunkSender::encode_batch(&batch, &mut rustc_hash::FxHashMap::default());
    let mut sender = ChunkSender::new();
    sender.enqueue_chunk(batch.chunks[0].position);
    assert_eq!(
        sender.commit_batch(&batch, &encoded, &recipient, 0),
        [batch.chunks[0].position]
    );
    let ClientPlatform::Java(client) = &mut recipient else {
        return Err("missing Java viewer".into());
    };
    let start = queued(client)?;
    let frame = queued(client)?;
    let end = queued(client)?;
    let mut start = &start[..];
    assert_eq!(start.get_var_int()?.0, CChunkBatchStart::to_id(version));
    assert!(start.is_empty());
    let mut end = &end[..];
    assert_eq!(end.get_var_int()?.0, CChunkBatchEnd::to_id(version));
    assert_eq!(end.get_var_int()?.0, 1);
    assert!(end.is_empty());
    assert_eq!(client.queued_packets_for_test(), Some(0));
    assert_ne!(frame, encoded[0].payload);
    check_column(&frame, version, registry)
}
