use sculith_data::data_component_impl::MapIdImpl;
use sculith_data::item_stack::ItemStack;
use sculith_data::translation;
use sculith_inventory::Inventory;
use sculith_util::PermissionLvl;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;
use sculith_util::text::hover::HoverEvent;

use super::item::{equipment_slot, replace_player_item};
use crate::command::argument_builder::{
    ArgumentBuilder, LiteralArgumentBuilder, argument, command, literal,
};
use crate::command::argument_types::argument_type::JavaClientArgumentType;
use crate::command::argument_types::client_parsed::{ClientParsed, IdStringArgumentType};
use crate::command::argument_types::coordinates::block_pos::BlockPosArgumentType;
use crate::command::argument_types::coordinates::vec3::Vec3ArgumentType;
use crate::command::argument_types::core::integer::IntegerArgumentType;
use crate::command::argument_types::core::string::StringArgumentType;
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::argument_types::item::ItemStackArgumentType;
use crate::command::argument_types::slot::SlotArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::command::suggestion::provider::{SuggestionProvider, SuggestionProviderResult};
use crate::command::suggestion::suggestions::SuggestionsBuilder;
use crate::entity::{EntityBase, player::Player};
use crate::world::loot::{LootContextParameters, LootTableHandle};
use crate::world::map::{ExplorerSearches, PendingExplorer};

const DESCRIPTION: &str =
    "Drops the given loot table into the specified inventory or into the world.";
const PERMISSION: &str = "minecraft:command.loot";

static ERROR_INVALID_LOOT_TABLE: CommandErrorType<1> = CommandErrorType::new(
    translation::bedrock::COMMANDS_LOOT_FAILURE_INVALIDLOOTTABLE,
    "Loot table '%s' not found",
);

struct LootTableSuggestionProvider;

impl SuggestionProvider for LootTableSuggestionProvider {
    fn suggest(
        &self,
        context: &CommandContext,
        builder: SuggestionsBuilder,
    ) -> SuggestionProviderResult {
        let manager = context
            .source
            .server
            .as_ref()
            .map(|server| server.datapack_manager.as_ref());
        builder
            .filter_and_suggest_iter(crate::data::datapack::DatapackManager::loot_table_choices(
                manager,
            ))
            .build()
    }
}

static ERROR_NO_HELD_ITEMS: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_DROP_NO_HELD_ITEMS,
    translation::java::COMMANDS_DROP_NO_HELD_ITEMS,
);

static ERROR_NO_ENTITY_LOOT_TABLE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_DROP_NO_LOOT_TABLE,
    translation::java::COMMANDS_DROP_NO_LOOT_TABLE,
);

static ERROR_NO_BLOCK_LOOT_TABLE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_DROP_NO_LOOT_TABLE_BLOCK,
    translation::java::COMMANDS_DROP_NO_LOOT_TABLE_BLOCK,
);

static ERROR_NOT_CONTAINER: CommandErrorType<3> = CommandErrorType::new(
    translation::java::COMMANDS_ITEM_TARGET_NOT_A_CONTAINER,
    translation::java::COMMANDS_ITEM_TARGET_NOT_A_CONTAINER,
);

static ERROR_NO_SUCH_SLOT: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_ITEM_TARGET_NO_SUCH_SLOT,
    translation::java::COMMANDS_ITEM_TARGET_NO_SUCH_SLOT,
);

#[derive(Clone, Copy)]
enum Target {
    Give,
    Spawn,
    Insert,
    ReplaceEntity { has_count: bool },
    ReplaceBlock { has_count: bool },
}

#[derive(Clone, Copy)]
enum ToolSource {
    None,
    Item,
    MainHand,
    OffHand,
}

#[derive(Clone, Copy)]
enum Source {
    Loot,
    Kill,
    Mine { tool: ToolSource },
    Fish { tool: ToolSource },
}

struct LootExecutor {
    target: Target,
    source: Source,
}

fn distribute_to_container(
    inventory: &dyn Inventory,
    mut stack: ItemStack,
    maps: &mut [PendingExplorer],
) -> bool {
    let limit = stack
        .get_max_stack_size()
        .min(inventory.get_max_count_per_stack());
    let mut changed = false;
    for i in 0..inventory.size() {
        if stack.is_empty() {
            break;
        }
        if !inventory.is_valid_slot_for(i, &stack) {
            continue;
        }
        let mut slot = inventory.get_stack(i);
        if !slot.is_empty() && !slot.are_items_and_components_equal(&stack) {
            continue;
        }
        let capacity = if slot.is_empty() {
            limit
        } else {
            limit.saturating_sub(slot.item_count)
        };
        let count = stack.item_count.min(capacity);
        if count == 0 {
            continue;
        }
        if slot.is_empty() {
            slot = stack.split(count);
        } else {
            slot.increment(count);
            stack.decrement(count);
        }
        PendingExplorer::publish_for(maps, &slot);
        inventory.set_stack(i, slot);
        changed = true;
    }
    changed
}

fn replace_block_slots(
    inventory: &dyn Inventory,
    start: usize,
    count: usize,
    drops: &[ItemStack],
    maps: &mut [PendingExplorer],
) -> Vec<ItemStack> {
    let mut used = Vec::new();
    // An explicit count is an arbitrary command integer, not a slot bound.
    for offset in 0..count.min(inventory.size().saturating_sub(start)) {
        let slot = start + offset;
        let item = drops.get(offset).unwrap_or(ItemStack::EMPTY);
        if !item.is_empty() && !inventory.is_valid_slot_for(slot, item) {
            continue;
        }
        PendingExplorer::publish_for(maps, item);
        inventory.set_stack(slot, item.clone());
        used.push(item.clone());
    }
    used
}

fn give_stack(player: &Player, stack: &ItemStack, maps: &mut [PendingExplorer]) -> bool {
    let mut remaining = stack.clone();
    let inventory = player.inventory();
    let inserted = {
        let _inventory_edit = player.hold_bedrock_inventory_edit();
        if maps.is_empty() || stack.get_data_component::<MapIdImpl>().is_none() {
            inventory.insert_stack_anywhere(&mut remaining)
        } else {
            // Check the actual slots before publication. The pickup approval runs
            // under the inventory locks, without calling out to plugins.
            inventory.plan_pickup(&remaining).is_some_and(|plan| {
                inventory.commit_pickup(plan, &mut remaining, || {
                    PendingExplorer::publish_for(maps, stack);
                    true
                })
            })
        }
    };
    if remaining.is_empty() {
        return inserted;
    }
    player.try_drop_item(remaining, || {
        PendingExplorer::publish_for(maps, stack);
        true
    }) || inserted
}

fn get_hand_item(
    context: &CommandContext,
    is_mainhand: bool,
) -> Result<Option<ItemStack>, CommandSyntaxError> {
    context.source.as_player().map_or_else(
        || {
            let display_name = TextComponent::text("Server");
            Err(ERROR_NO_HELD_ITEMS.create_without_context(display_name))
        },
        |player| {
            let stack = if is_mainhand {
                let slot = player.inventory().get_selected_slot() as usize;
                player.inventory().get_stack(slot)
            } else {
                player.inventory().get_stack(40)
            };
            Ok(Some(stack))
        },
    )
}

fn replace_entity_slots(
    entity: &dyn EntityBase,
    start_slot: usize,
    count: usize,
    drops: &[ItemStack],
    used_items: &mut Vec<ItemStack>,
    maps: &mut [PendingExplorer],
) {
    // The last supported target is the player's ender chest slot 26.
    let end = start_slot.saturating_add(count).min(227);
    if let Some(player) = entity.get_player() {
        let Some(live) = player.world().get_player_by_uuid(player.gameprofile.id) else {
            return;
        };
        let selected = usize::from(live.inventory().get_selected_slot());
        for slot in start_slot..end {
            // A wide range may address the selected hotbar slot again as
            // weapon.mainhand. Only publish and send its final contents.
            if slot == selected && end > 98 {
                continue;
            }
            let item = drops.get(slot - start_slot).unwrap_or(ItemStack::EMPTY);
            if replace_player_item(&live, slot, item, || {
                PendingExplorer::publish_for(maps, item);
            }) {
                used_items.push(item.clone());
            }
        }
    } else if let Some(living) = entity.get_living_entity() {
        for slot in start_slot..end {
            let Some(eq) = equipment_slot(slot) else {
                continue;
            };
            let item = drops.get(slot - start_slot).unwrap_or(ItemStack::EMPTY);
            PendingExplorer::publish_for(maps, item);
            living
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(&eq, item.clone());
            living.send_equipment_changes(&[(eq, item.clone())]);
            used_items.push(item.clone());
        }
    }
}

fn send_callback(context: &CommandContext, drops: &[ItemStack], table_id: Option<&str>) {
    let msg = match (drops.len(), table_id) {
        (1, Some(table)) => {
            let drop = &drops[0];
            let item = drop.item;
            let item_name = item.registry_key;
            let display_comp = TextComponent::text("[")
                .add_child(item.translated_name())
                .add_child(TextComponent::text("]"))
                .hover_event(HoverEvent::ShowItem {
                    id: item_name.to_string().into(),
                    count: Some(drop.item_count as i32),
                    components: None,
                });
            TextComponent::translate_cross(
                translation::java::COMMANDS_DROP_SUCCESS_SINGLE_WITH_TABLE,
                translation::bedrock::COMMANDS_LOOT_SUCCESS,
                [
                    TextComponent::text(drop.item_count.to_string()),
                    display_comp,
                    TextComponent::text(table.to_string()),
                ],
            )
        }
        (1, None) => {
            let drop = &drops[0];
            let item = drop.item;
            let item_name = item.registry_key;
            let display_comp = TextComponent::text("[")
                .add_child(item.translated_name())
                .add_child(TextComponent::text("]"))
                .hover_event(HoverEvent::ShowItem {
                    id: item_name.to_string().into(),
                    count: Some(drop.item_count as i32),
                    components: None,
                });
            TextComponent::translate_cross(
                translation::java::COMMANDS_DROP_SUCCESS_SINGLE,
                translation::bedrock::COMMANDS_LOOT_SUCCESS,
                [
                    TextComponent::text(drop.item_count.to_string()),
                    display_comp,
                ],
            )
        }
        (count, Some(table)) => TextComponent::translate_cross(
            translation::java::COMMANDS_DROP_SUCCESS_MULTIPLE_WITH_TABLE,
            translation::bedrock::COMMANDS_LOOT_SUCCESS,
            [
                TextComponent::text(count.to_string()),
                TextComponent::text(table.to_string()),
            ],
        ),
        (count, None) => TextComponent::translate_cross(
            translation::java::COMMANDS_DROP_SUCCESS_MULTIPLE,
            translation::bedrock::COMMANDS_LOOT_SUCCESS,
            [TextComponent::text(count.to_string())],
        ),
    };
    context.source.send_feedback(msg, true);
}

impl CommandExecutor for LootExecutor {
    #[expect(clippy::too_many_lines)]
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let mut drops = Vec::new();
        let mut maps = Vec::new();
        // Loot and kill use the command origin, including execute positioned.
        // All victims share one search budget and one set of provisional IDs.
        let mut searches = ExplorerSearches::default();
        let mut roll = |table: &LootTableHandle, params: &LootContextParameters<'_>| {
            let (items, pending) = table.roll_for_command(rand::random(), params, &mut searches);
            drops.extend(items);
            maps.extend(pending);
        };
        let mut table_id_for_callback: Option<String> = None;

        match self.source {
            Source::Fish { tool } => {
                let loot_table_str = StringArgumentType::get(context, "loot_table")?;
                let key = if loot_table_str.contains(':') {
                    loot_table_str.to_string()
                } else {
                    format!("minecraft:{loot_table_str}")
                };

                let pos = BlockPosArgumentType::get_block_pos(context, "pos")?;
                let tool_stack = match tool {
                    ToolSource::None => None,
                    ToolSource::Item => Some(ItemStackArgumentType::get(context, "tool")?),
                    ToolSource::MainHand => get_hand_item(context, true)?,
                    ToolSource::OffHand => get_hand_item(context, false)?,
                };

                let loot_table = context
                    .server()
                    .datapack_manager
                    .get_loot_table(&key)
                    .ok_or_else(|| {
                        ERROR_INVALID_LOOT_TABLE
                            .create_without_context(TextComponent::text(loot_table_str.to_string()))
                    })?;

                let params = LootContextParameters {
                    world: Some(context.world()),
                    position: Some(Vector3::new(
                        f64::from(pos.0.x) + 0.5,
                        f64::from(pos.0.y) + 0.5,
                        f64::from(pos.0.z) + 0.5,
                    )),
                    tool: Some(tool_stack.unwrap_or_else(|| ItemStack::EMPTY.clone())),
                    ..Default::default()
                };
                roll(&loot_table, &params);
            }
            Source::Loot => {
                let loot_table_str = StringArgumentType::get(context, "loot_table")?;
                let key = if loot_table_str.contains(':') {
                    loot_table_str.to_string()
                } else {
                    format!("minecraft:{loot_table_str}")
                };

                let loot_table = context
                    .server()
                    .datapack_manager
                    .get_loot_table(&key)
                    .ok_or_else(|| {
                        ERROR_INVALID_LOOT_TABLE
                            .create_without_context(TextComponent::text(loot_table_str.to_string()))
                    })?;

                let params = LootContextParameters {
                    world: Some(context.world()),
                    position: Some(context.source.position),
                    ..Default::default()
                };
                roll(&loot_table, &params);
            }
            Source::Kill => {
                let target_entities = EntityArgumentType::get_entities(context, "target")?;
                let killer = context.source.as_player();
                let killer_tool = killer.as_ref().map(|p| {
                    p.inventory()
                        .get_stack(p.inventory().get_selected_slot() as usize)
                });
                let params = LootContextParameters {
                    world: Some(context.world()),
                    killed_by_player: Some(killer.is_some()),
                    tool: killer_tool,
                    position: Some(context.source.position),
                    ..Default::default()
                };

                let mut last_key = None;
                for entity in &target_entities {
                    let resource_name = entity.get_entity().entity_type.resource_name;
                    let key = format!("minecraft:entities/{resource_name}");
                    if let Some(loot_table) = context.server().datapack_manager.get_loot_table(&key)
                    {
                        let params = LootContextParameters {
                            this_entity: Some(entity.as_ref()),
                            killer_entity: killer
                                .as_ref()
                                .map(|player| player.as_ref() as &dyn crate::entity::EntityBase),
                            direct_killer_entity: killer
                                .as_ref()
                                .map(|player| player.as_ref() as &dyn crate::entity::EntityBase),
                            is_on_fire: Some(
                                entity
                                    .get_entity()
                                    .fire_ticks
                                    .load(std::sync::atomic::Ordering::Relaxed)
                                    > 0,
                            ),
                            ..params.clone()
                        };
                        roll(&loot_table, &params);
                        last_key = Some(key);
                    }
                }

                if drops.is_empty() && last_key.is_none() {
                    let display_name = target_entities.first().map_or_else(
                        || TextComponent::text("selected entity"),
                        |target| target.as_ref().get_display_name(),
                    );
                    return Err(ERROR_NO_ENTITY_LOOT_TABLE.create_without_context(display_name));
                }
                table_id_for_callback = last_key;
            }
            Source::Mine { tool } => {
                let pos = BlockPosArgumentType::get_block_pos(context, "pos")?;
                let world = context.world();
                let block_state = world.get_block_state(&pos);
                let block = world.get_block(&pos);
                let key = block.loot_table.ok_or_else(|| {
                    ERROR_NO_BLOCK_LOOT_TABLE
                        .create_without_context(TextComponent::text(block.name.to_string()))
                })?;

                let loot_table = context
                    .server()
                    .datapack_manager
                    .get_loot_table(key)
                    .ok_or_else(|| {
                        ERROR_NO_BLOCK_LOOT_TABLE
                            .create_without_context(TextComponent::text(block.name.to_string()))
                    })?;

                let tool_stack = match tool {
                    ToolSource::None => None,
                    ToolSource::Item => Some(ItemStackArgumentType::get(context, "tool")?),
                    ToolSource::MainHand => get_hand_item(context, true)?,
                    ToolSource::OffHand => get_hand_item(context, false)?,
                };

                let params = LootContextParameters {
                    world: Some(context.world()),
                    block_state: Some(block_state),
                    tool: Some(tool_stack.unwrap_or_else(|| ItemStack::EMPTY.clone())),
                    position: Some(Vector3::new(
                        f64::from(pos.0.x) + 0.5,
                        f64::from(pos.0.y) + 0.5,
                        f64::from(pos.0.z) + 0.5,
                    )),
                    ..Default::default()
                };
                roll(&loot_table, &params);
                table_id_for_callback = Some(key.to_string());
            }
        }

        match self.target {
            Target::Give => {
                let targets = EntityArgumentType::get_players(context, "players")?;
                let mut used_items = Vec::new();
                for stack in &drops {
                    for player in &targets {
                        if give_stack(player, stack, &mut maps) {
                            used_items.push(stack.clone());
                        }
                    }
                }
                send_callback(context, &used_items, table_id_for_callback.as_deref());
                Ok(used_items.len() as i32)
            }
            Target::Spawn => {
                let pos = Vec3ArgumentType::get_vector3(context, "targetPos")?;
                let world = context.world();
                let block_pos = BlockPos::new(
                    pos.x.floor() as i32,
                    pos.y.floor() as i32,
                    pos.z.floor() as i32,
                );
                drops.retain(|stack| {
                    world.try_drop_stack(&block_pos, stack.clone(), || {
                        PendingExplorer::publish_for(&mut maps, stack);
                        true
                    })
                });
                send_callback(context, &drops, table_id_for_callback.as_deref());
                Ok(drops.len() as i32)
            }
            Target::Insert => {
                let pos = BlockPosArgumentType::get_block_pos(context, "targetPos")?;
                let world = context.world().clone();
                let block_entity = world.get_block_entity(&pos).ok_or_else(|| {
                    ERROR_NOT_CONTAINER.create_without_context(
                        TextComponent::text(pos.0.x.to_string()),
                        TextComponent::text(pos.0.y.to_string()),
                        TextComponent::text(pos.0.z.to_string()),
                    )
                })?;
                let inventory = block_entity.get_inventory().ok_or_else(|| {
                    ERROR_NOT_CONTAINER.create_without_context(
                        TextComponent::text(pos.0.x.to_string()),
                        TextComponent::text(pos.0.y.to_string()),
                        TextComponent::text(pos.0.z.to_string()),
                    )
                })?;

                let mut used_items = Vec::new();
                for stack in &drops {
                    if distribute_to_container(inventory.as_ref(), stack.clone(), &mut maps) {
                        used_items.push(stack.clone());
                    }
                }
                send_callback(context, &used_items, table_id_for_callback.as_deref());
                Ok(used_items.len() as i32)
            }
            Target::ReplaceBlock { has_count } => {
                let pos = BlockPosArgumentType::get_block_pos(context, "targetPos")?;
                let slot = SlotArgumentType::get(context, "slot")?;
                let count = if has_count {
                    IntegerArgumentType::get(context, "count")? as usize
                } else {
                    drops.len()
                };

                let world = context.world().clone();
                let block_entity = world.get_block_entity(&pos).ok_or_else(|| {
                    ERROR_NOT_CONTAINER.create_without_context(
                        TextComponent::text(pos.0.x.to_string()),
                        TextComponent::text(pos.0.y.to_string()),
                        TextComponent::text(pos.0.z.to_string()),
                    )
                })?;
                let inventory = block_entity.get_inventory().ok_or_else(|| {
                    ERROR_NOT_CONTAINER.create_without_context(
                        TextComponent::text(pos.0.x.to_string()),
                        TextComponent::text(pos.0.y.to_string()),
                        TextComponent::text(pos.0.z.to_string()),
                    )
                })?;

                if slot >= inventory.size() {
                    return Err(ERROR_NO_SUCH_SLOT
                        .create_without_context(TextComponent::text(slot.to_string())));
                }

                let used_items =
                    replace_block_slots(inventory.as_ref(), slot, count, &drops, &mut maps);
                send_callback(context, &used_items, table_id_for_callback.as_deref());
                Ok(used_items.len() as i32)
            }
            Target::ReplaceEntity { has_count } => {
                let entities = EntityArgumentType::get_entities(context, "entities")?;
                let slot = SlotArgumentType::get(context, "slot")?;
                let count = if has_count {
                    IntegerArgumentType::get(context, "count")? as usize
                } else {
                    drops.len()
                };

                let mut used_items = Vec::new();
                for target in &entities {
                    replace_entity_slots(
                        target.as_ref(),
                        slot,
                        count,
                        &drops,
                        &mut used_items,
                        &mut maps,
                    );
                }

                if used_items.is_empty() && !entities.is_empty() {
                    return Err(ERROR_NO_SUCH_SLOT
                        .create_without_context(TextComponent::text(slot.to_string())));
                }

                send_callback(context, &used_items, table_id_for_callback.as_deref());
                Ok(used_items.len() as i32)
            }
        }
    }
}

fn add_sources(target: Target) -> Vec<LiteralArgumentBuilder> {
    vec![
        literal("fish").then(
            argument(
                "loot_table",
                ClientParsed::new(IdStringArgumentType, JavaClientArgumentType::LootTable),
            )
            .suggests(LootTableSuggestionProvider)
            .then(
                argument("pos", BlockPosArgumentType)
                    .executes(LootExecutor {
                        target,
                        source: Source::Fish {
                            tool: ToolSource::None,
                        },
                    })
                    .then(
                        argument("tool", ItemStackArgumentType).executes(LootExecutor {
                            target,
                            source: Source::Fish {
                                tool: ToolSource::Item,
                            },
                        }),
                    )
                    .then(literal("mainhand").executes(LootExecutor {
                        target,
                        source: Source::Fish {
                            tool: ToolSource::MainHand,
                        },
                    }))
                    .then(literal("offhand").executes(LootExecutor {
                        target,
                        source: Source::Fish {
                            tool: ToolSource::OffHand,
                        },
                    })),
            ),
        ),
        literal("loot").then(
            argument(
                "loot_table",
                ClientParsed::new(IdStringArgumentType, JavaClientArgumentType::LootTable),
            )
            .suggests(LootTableSuggestionProvider)
            .executes(LootExecutor {
                target,
                source: Source::Loot,
            }),
        ),
        literal("kill").then(argument("target", EntityArgumentType::Entities).executes(
            LootExecutor {
                target,
                source: Source::Kill,
            },
        )),
        literal("mine").then(
            argument("pos", BlockPosArgumentType)
                .executes(LootExecutor {
                    target,
                    source: Source::Mine {
                        tool: ToolSource::None,
                    },
                })
                .then(
                    argument("tool", ItemStackArgumentType).executes(LootExecutor {
                        target,
                        source: Source::Mine {
                            tool: ToolSource::Item,
                        },
                    }),
                )
                .then(literal("mainhand").executes(LootExecutor {
                    target,
                    source: Source::Mine {
                        tool: ToolSource::MainHand,
                    },
                }))
                .then(literal("offhand").executes(LootExecutor {
                    target,
                    source: Source::Mine {
                        tool: ToolSource::OffHand,
                    },
                })),
        ),
    ]
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    let mut give_arg = argument("players", EntityArgumentType::Players);
    for src in add_sources(Target::Give) {
        give_arg = give_arg.then(src);
    }

    let mut spawn_arg = argument("targetPos", Vec3ArgumentType::Default);
    for src in add_sources(Target::Spawn) {
        spawn_arg = spawn_arg.then(src);
    }

    let mut insert_arg = argument("targetPos", BlockPosArgumentType);
    for src in add_sources(Target::Insert) {
        insert_arg = insert_arg.then(src);
    }

    let mut replace_block_slot = argument("slot", SlotArgumentType);
    for src in add_sources(Target::ReplaceBlock { has_count: false }) {
        replace_block_slot = replace_block_slot.then(src);
    }
    let mut replace_block_count = argument("count", IntegerArgumentType::with_min(0));
    for src in add_sources(Target::ReplaceBlock { has_count: true }) {
        replace_block_count = replace_block_count.then(src);
    }
    let replace_block_slot = replace_block_slot.then(replace_block_count);

    let mut replace_entity_slot = argument("slot", SlotArgumentType);
    for src in add_sources(Target::ReplaceEntity { has_count: false }) {
        replace_entity_slot = replace_entity_slot.then(src);
    }
    let mut replace_entity_count = argument("count", IntegerArgumentType::with_min(0));
    for src in add_sources(Target::ReplaceEntity { has_count: true }) {
        replace_entity_count = replace_entity_count.then(src);
    }
    let replace_entity_slot = replace_entity_slot.then(replace_entity_count);

    let builder = command("loot", DESCRIPTION)
        .requires(PERMISSION)
        .then(literal("give").then(give_arg))
        .then(literal("spawn").then(spawn_arg))
        .then(literal("insert").then(insert_arg))
        .then(
            literal("replace")
                .then(
                    literal("block")
                        .then(argument("targetPos", BlockPosArgumentType).then(replace_block_slot)),
                )
                .then(literal("entity").then(
                    argument("entities", EntityArgumentType::Entities).then(replace_entity_slot),
                )),
        );

    dispatcher.register(builder);
}

#[cfg(test)]
mod tests;
