//! Checks on state that the server and this plugin use through separate copies of the engine.

use std::{
    sync::{
        Arc, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use sculith_core::{
    command::{
        CommandSender,
        argument_builder::{ArgumentBuilder, command},
        context::command_context::CommandContext,
        node::{CommandExecutor, CommandExecutorResult},
    },
    entity::{Entity, EntityBase},
    plugin::{
        BoxFuture, Context, EventHandler, EventPriority, server::server_load::ServerLoadEvent,
    },
    server::Server,
    world::scoreboard::{CollisionRule, NameTagVisibility, NoTarget, Team},
};
use sculith_data::{
    data_component_impl::EquipmentSlot, dimension::Dimension, item::Item, item_stack::ItemStack,
};
use sculith_util::{
    math::vector2::Vector2,
    text::{TextComponent, color::NamedColor},
};

pub fn register(context: &Arc<Context>) {
    context.register_event::<ServerLoadEvent, _>(
        Arc::new(SharedState(Arc::downgrade(context))),
        EventPriority::Normal,
        true,
    );
    context.register_command(
        command("interop_stop", "Stop the server from a native plugin")
            .executes(StopServer)
            .build(),
        "minecraft:command.stop",
    );
}

/// How long a busy machine may take for something that normally happens at once.
const PATIENCE: Duration = Duration::from_secs(20);

struct StopServer;

impl CommandExecutor for StopServer {
    fn execute(&self, _context: &CommandContext) -> CommandExecutorResult {
        sculith_core::stop_server();
        Ok(1)
    }
}

type Check = fn(&Context) -> Result<(), String>;

struct SharedState(Weak<Context>);

impl EventHandler<ServerLoadEvent> for SharedState {
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        _event: &'a mut ServerLoadEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let Some(context) = self.0.upgrade() else {
                return;
            };
            let checks: [Check; 6] = [
                values_in_use_survive_a_change,
                entity_ids_are_unique,
                item_stack_ids_are_unique,
                teams_apply_to_server_entities,
                positions_are_loaded_whole,
                waiting_for_a_plugin_ends,
            ];
            let mut passed = true;
            for check in checks {
                if let Err(error) = check(&context) {
                    passed = false;
                    context.log(format!("PROBE_NATIVE_STATE_FAILED {error}"));
                }
            }
            if passed {
                context.log("PROBE_NATIVE_STATE_SHARED");
            }
        })
    }
}

struct Ignore;

impl EventHandler<ServerLoadEvent> for Ignore {}

fn values_in_use_survive_a_change(context: &Context) -> Result<(), String> {
    // The server is reading this map right now to call us. Registering a listener replaces it.
    let dispatched = Arc::downgrade(&context.handlers.load());
    context.register_event::<ServerLoadEvent, _>(Arc::new(Ignore), EventPriority::Normal, false);
    if dispatched.strong_count() == 0 {
        return Err("registering a listener freed the map the server was reading".into());
    }
    Ok(())
}

/// Has the server's copy of the engine execute a command.
fn run(server: &Arc<Server>, command: &str) {
    server
        .command_dispatcher
        .load()
        .handle_command(&CommandSender::Console.into_source(server), command);
}

/// Summons an armor stand with a stone in its hand.
fn summon(server: &Arc<Server>) -> Result<Arc<dyn EntityBase>, String> {
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let before = world.entities.load().len();
    run(
        server,
        "summon minecraft:armor_stand 8 100 8 {equipment:{mainhand:{id:\"stone\",count:1}}}",
    );
    let entities = world.entities.load();
    entities
        .get(before)
        .cloned()
        .ok_or_else(|| "summon did not add an entity".into())
}

fn entity_ids_are_unique(context: &Context) -> Result<(), String> {
    let own = Entity::reserve_ids(1000);
    let summoned = summon(&context.server)?.get_entity().entity_id;
    if (own..own + 1000).contains(&summoned) {
        return Err(format!(
            "the server used entity ID {summoned} of a plugin entity again"
        ));
    }
    Ok(())
}

fn item_stack_ids_are_unique(context: &Context) -> Result<(), String> {
    let before = ItemStack::new(1, &Item::STONE).uid;
    let summoned = summon(&context.server)?;
    let after = ItemStack::new(1, &Item::STONE).uid;
    let held = summoned
        .get_living_entity()
        .ok_or("the armor stand is not a living entity")?
        .entity_equipment
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&EquipmentSlot::MAIN_HAND);
    if held.is_empty() {
        return Err("the armor stand holds nothing".into());
    }
    if held.uid <= before || held.uid >= after {
        return Err(format!(
            "the server used item stack ID {} between {before} and {after} of the plugin",
            held.uid
        ));
    }
    Ok(())
}

fn teams_apply_to_server_entities(context: &Context) -> Result<(), String> {
    let entity = summon(&context.server)?;
    let world = entity.get_entity().world.load_full();
    let scoreboard = || {
        world
            .scoreboard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    };
    scoreboard().add_team(
        &NoTarget,
        Team {
            name: "interop".into(),
            display_name: TextComponent::text("interop"),
            options: 0,
            nametag_visibility: NameTagVisibility::Always,
            collision_rule: CollisionRule::Always,
            color: NamedColor::White,
            player_prefix: TextComponent::text(""),
            player_suffix: TextComponent::text(""),
            players: vec![entity.get_scoreboard_name()],
        },
    );
    let team = entity.get_team_name();
    // The next launch opens the same world.
    scoreboard().remove_team(&NoTarget, "interop");
    team.map(|_| ())
        .ok_or_else(|| "the server ignored the team a plugin put its entity in".into())
}

fn positions_are_loaded_whole(context: &Context) -> Result<(), String> {
    let entity = summon(&context.server)?;
    let entity = entity.get_entity();
    // The server moves the entity between these two places for a second, or longer if the plugin
    // has not seen it at both of them by then.
    let places = [4.0f64, 12.0].map(|x| (x, AtomicBool::new(false)));
    let seen_everywhere = || places.iter().all(|(_, seen)| seen.load(Ordering::Relaxed));
    let done = AtomicBool::new(false);
    let mixed = thread::scope(|scope| {
        let reader = scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                let pos = entity.pos.load();
                if pos.x.to_bits() != pos.z.to_bits() {
                    return Some(pos);
                }
                for (x, seen) in &places {
                    if x.to_bits() == pos.x.to_bits() {
                        seen.store(true, Ordering::Relaxed);
                    }
                }
            }
            None
        });
        let start = Instant::now();
        let is_enough = || {
            start.elapsed() > PATIENCE
                || (start.elapsed() > Duration::from_secs(1) && seen_everywhere())
        };
        while !reader.is_finished() && !is_enough() {
            for (x, _) in &places {
                run(
                    &context.server,
                    &format!("teleport {} {x:.1} 100 {x:.1}", entity.entity_uuid),
                );
            }
        }
        done.store(true, Ordering::Relaxed);
        reader.join()
    });
    match mixed {
        Ok(None) if seen_everywhere() => Ok(()),
        Ok(None) => Err("the plugin did not see the server move an entity".into()),
        Ok(Some(pos)) => Err(format!(
            "loaded a mix of two positions while the server moved an entity: {pos:?}"
        )),
        Err(_) => Err("the thread that loads the position panicked".into()),
    }
}

fn waiting_for_a_plugin_ends(context: &Context) -> Result<(), String> {
    let server = context.server.clone();
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let in_use = world.level.loaded_chunks.entry(Vector2::new(0, 0));

    let (progress, reached) = mpsc::channel();
    thread::spawn(move || {
        let _ = progress.send(());
        // This looks for the chunk whose entry is in use.
        run(&server, "execute if loaded 8 100 8");
        let _ = progress.send(());
    });
    reached
        .recv_timeout(PATIENCE)
        .map_err(|_| "the thread that looks for a chunk did not start")?;
    if reached.recv_timeout(Duration::from_secs(1)).is_ok() {
        return Err("the server did not wait for the entry a plugin uses".into());
    }
    drop(in_use);
    reached
        .recv_timeout(PATIENCE)
        .map_err(|_| "the server still waits for the entry a plugin used".into())
}
