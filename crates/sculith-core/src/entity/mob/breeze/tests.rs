use super::BreezeEntity;
use crate::entity::{
    Entity, EntityBase,
    ai::test_support::world,
    mob::Mob,
    r#type::{from_type, load_entity},
};
use crate::world::World;
use sculith_data::{
    Block,
    entity::{EntityPose, EntityType},
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::{chunk::ChunkData, world::BlockFlags};
use std::sync::{Arc, atomic::Ordering::Relaxed};
use uuid::Uuid;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

fn encounter(world: &Arc<World>) -> (Arc<BreezeEntity>, Arc<dyn EntityBase>) {
    world.level.loaded_chunks.insert(
        BlockPos::new(6, 64, 2).chunk_position(),
        ChunkData::empty_sync(0, 0),
    );
    let breeze = BreezeEntity::new(Entity::new(
        world.clone(),
        Vector3::new(6.5, 64.0, 2.5),
        &EntityType::BREEZE,
    ));
    breeze.get_entity().on_ground.store(true, Relaxed);
    breeze.get_entity().head_yaw.store(0.0);
    breeze.init_data_tracker();
    // Fix the target instead of relying on a random target-search tick.
    let target = golem(world, 10.5);
    breeze.mob_entity.set_target(Some(target.clone()));
    (breeze, target)
}

fn golem(world: &Arc<World>, z: f64) -> Arc<dyn EntityBase> {
    from_type(
        &EntityType::IRON_GOLEM,
        Vector3::new(6.5, 64.0, z),
        world,
        Uuid::new_v4(),
    )
}

fn advance(breeze: &BreezeEntity, ticks: std::ops::RangeInclusive<i32>) {
    for tick in ticks {
        breeze.get_entity().tick_count.store(tick, Relaxed);
        breeze.get_mob_entity().server_ai_step(breeze, breeze);
    }
}

fn shots(world: &World) -> Vec<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .filter(|actor| actor.get_entity().entity_type == &EntityType::BREEZE_WIND_CHARGE)
        .cloned()
        .collect()
}

#[tokio::test]
async fn breeze_fires_an_owned_charge_after_windup_and_preserves_it_on_reload() -> TestResult {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let (breeze, _target) = encounter(&world);
    advance(&breeze, 1..=15);
    assert!(shots(&world).is_empty());
    assert_eq!(breeze.get_entity().pose.load(), EntityPose::Shooting);
    advance(&breeze, 16..=16);
    let fired = shots(&world);
    assert_eq!(fired.len(), 1);
    let shot = fired.first().ok_or("missing breeze wind charge")?;
    let entity = shot.get_entity();
    let velocity = entity.velocity.load();
    assert!(velocity.z > 0.5 && velocity.z < 0.9 && velocity.x.abs() < 0.1);
    let mut nbt = NbtCompound::new();
    shot.write_nbt(&mut nbt);
    let restored = load_entity(entity.entity_type, entity.pos.load(), &nbt, &world);
    for actor in [shot.as_ref(), restored.as_ref()] {
        assert!(
            actor
                .get_projectile_owner()
                .is_some_and(|owner| owner.matches(breeze.get_entity()))
        );
        assert_eq!(actor.get_entity().velocity.load(), velocity);
    }
    advance(&breeze, 17..=44);
    assert_eq!(shots(&world).len(), 1);
    advance(&breeze, 45..=45);
    assert_eq!(shots(&world).len(), 2);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn breeze_loses_its_charge_behind_a_wall_and_when_retargeted() -> TestResult {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let (breeze, _target) = encounter(&world);
    advance(&breeze, 1..=13);
    let wall = |block: &Block| {
        for y in 64..=67 {
            world.set_block_state(
                &BlockPos::new(6, y, 6),
                block.default_state.id,
                BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE,
            );
        }
    };
    wall(&Block::STONE);
    advance(&breeze, 14..=17);
    assert!(shots(&world).is_empty());
    assert_eq!(breeze.get_entity().pose.load(), EntityPose::Standing);
    wall(&Block::AIR);
    advance(&breeze, 18..=30);
    let other = golem(&world, 12.5);
    breeze.mob_entity.set_target(Some(other.clone()));
    advance(&breeze, 31..=45);
    assert!(shots(&world).is_empty());
    advance(&breeze, 46..=46);
    assert_eq!(shots(&world).len(), 1);
    other.get_entity().invulnerable.store(true, Relaxed);
    advance(&breeze, 47..=90);
    assert_eq!(shots(&world).len(), 1);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breeze_without_projectile_content_never_starts_a_shot() -> TestResult {
    use crate::{content::Content, data::VanillaData, server::Server};
    use sculith_config::{
        AdvancedConfiguration, BasicConfiguration, telemetry::TelemetryConfig, world::WorldPreset,
    };

    let folder = tempfile::tempdir()?;
    let packs =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packs/sculith-vanilla");
    for (selection, enabled) in [
        ("none", false),
        ("entity.breeze,entity.breeze_wind_charge", true),
        ("all", true),
    ] {
        let content = Content::load(&packs, selection)?;
        assert_eq!(content.entity(&EntityType::BREEZE), enabled);
        assert_eq!(content.entity(&EntityType::BREEZE_WIND_CHARGE), enabled);
    }
    let basic = BasicConfiguration {
        default_level_name: folder.path().join("world").to_string_lossy().into_owned(),
        packs_directory: packs,
        vanilla_modules: "entity.breeze".into(),
        allow_nether: false,
        allow_end: false,
        ..Default::default()
    };
    let mut advanced = AdvancedConfiguration::default();
    advanced.world.generator = WorldPreset::Flat;
    advanced.networking.bedrock.online_mode = false;
    let server = Server::new(
        basic,
        advanced,
        TelemetryConfig::default(),
        VanillaData::default(),
        Vec::new(),
    )
    .await?;
    let world = server
        .worlds
        .load()
        .first()
        .cloned()
        .ok_or("missing world")?;
    assert!(world.allows_entity(&EntityType::BREEZE));
    assert!(!world.allows_entity(&EntityType::BREEZE_WIND_CHARGE));
    let (breeze, _target) = encounter(&world);
    advance(&breeze, 1..=15);
    assert_eq!(breeze.get_entity().pose.load(), EntityPose::Standing);
    advance(&breeze, 16..=45);
    assert!(shots(&world).is_empty());
    server.shutdown().await;
    Ok(())
}
