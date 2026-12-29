use indexmap::IndexSet;
use rustc_hash::{FxBuildHasher, FxHashSet};
use sculith_protocol::{
    bedrock::client::CommandPermissionLevel,
    codec::{var_int::VarInt, var_uint::VarUInt},
    java::client::play::{
        ArgumentType, CCommands, ProtoNode, ProtoNodeType, StringProtoArgBehavior,
    },
};
use std::sync::Arc;

use crate::command::{
    CommandSource,
    argument_types::{tag_name::TagNameArgumentType, template::TemplateNameArgumentType},
    commands::{AdvancementCriterionArgumentType, TickingAreaNameArgumentType},
    node::{
        Redirection,
        attached::{ArgumentAttachedNode, AttachedNode, NodeId},
        dispatcher::CommandDispatcher,
        tree::ROOT_NODE_ID,
    },
};
use crate::entity::player::Player;
use crate::net::bedrock::CommandCatalogChoices;
use crate::server::Server;
use crate::world::ticking_area_completions;
use sculith_command::argument_types::{
    sound_event::sound_event_choices, team_color::TeamColorArgumentType,
};
use sculith_protocol::bedrock::client::available_commands::{
    CAvailableCommands, ChainedSubcommandData, ChainedSubcommandRelationship, CommandData,
    EnumData, OverloadData, ParamData, SoftEnumData, arg_flags, arg_types, param_options,
};
use sculith_protocol::java::client::play::SuggestionProviders;

mod dynamic;
mod overloads;
mod plugin;
mod registry;

pub(crate) use plugin::{PLUGIN_ENUMS, PluginChoices};

fn visible_root(
    node: &AttachedNode,
    dispatcher: &CommandDispatcher,
    source: &CommandSource,
) -> bool {
    let (name, lowercase) = match node {
        AttachedNode::Literal(child) => (&child.meta.literal, &child.meta.literal_lowercase),
        AttachedNode::Command(child) => (&child.meta.literal, &child.meta.literal_lowercase),
        _ => return true,
    };
    !dispatcher.is_disabled(lowercase)
        && node.requirements().evaluate(source)
        && (!name.starts_with("//") || dispatcher.tree.get(&name[1..]).is_none())
        && node
            .redirect()
            .and_then(|redirect| dispatcher.tree.resolve(redirect))
            .is_none_or(|target| {
                target == ROOT_NODE_ID || dispatcher.tree[target].requirements().evaluate(source)
            })
}

#[allow(clippy::too_many_lines)]
pub fn send_c_commands_packet(
    player: &Arc<Player>,
    server: &Arc<Server>,
    dispatcher: &CommandDispatcher,
) {
    let mut proto_nodes: Vec<ProtoNode> = Vec::with_capacity(dispatcher.tree.len());
    let source = &super::CommandSender::Player(player.clone()).into_source(server);
    for node in &dispatcher.tree {
        let children: Box<[VarInt]> = match node {
            AttachedNode::Root(_) => {
                // Drop disabled commands from the root's child list so they
                // disappear from the client's command graph (and tab-completion)
                // entirely.
                node.children_ref()
                    .values()
                    .copied()
                    .filter(|id| visible_root(&dispatcher.tree[*id], dispatcher, source))
                    .map(|id| VarInt((id.0.get() - 1) as i32))
                    .collect()
            }
            _ => node
                .children_ref()
                .values()
                .copied()
                .map(|id| VarInt((id.0.get() - 1) as i32))
                .collect(),
        };

        let redirect_target = node
            .redirect()
            .and_then(|redirection| dispatcher.tree.resolve(redirection))
            .map(|id| (id.0.get() - 1) as i32);

        let satisfies_requirements = node.requirements().evaluate(source);

        match node {
            AttachedNode::Root(_) => {
                proto_nodes.push(ProtoNode {
                    children,
                    node_type: ProtoNodeType::Root,
                });
            }
            AttachedNode::Literal(literal_attached_node) => {
                let name = if literal_attached_node.meta.literal.starts_with("//") {
                    &literal_attached_node.meta.literal[1..]
                } else {
                    &literal_attached_node.meta.literal
                };
                let node = ProtoNode {
                    children,
                    node_type: ProtoNodeType::Literal {
                        name,
                        is_executable: literal_attached_node.owned.command.is_some(),
                        redirect_target,
                        restricted: !satisfies_requirements,
                    },
                };
                proto_nodes.push(node);
            }
            AttachedNode::Command(command_attached_node) => {
                let name = if command_attached_node.meta.literal.starts_with("//") {
                    &command_attached_node.meta.literal[1..]
                } else {
                    &command_attached_node.meta.literal
                };
                let node = ProtoNode {
                    children,
                    node_type: ProtoNodeType::Literal {
                        name,
                        is_executable: command_attached_node.owned.command.is_some(),
                        redirect_target,
                        restricted: !satisfies_requirements,
                    },
                };
                proto_nodes.push(node);
            }
            AttachedNode::Argument(argument_attached_node) => {
                let arg_type = &argument_attached_node.meta.argument_type;

                let node = ProtoNode {
                    children,
                    node_type: ProtoNodeType::Argument {
                        name: &argument_attached_node.meta.name,
                        is_executable: argument_attached_node.owned.command.is_some(),
                        parser: arg_type.client_side_parser(),
                        override_suggestion_type: if argument_attached_node
                            .meta
                            .suggestion_provider
                            .is_some()
                        {
                            Some(SuggestionProviders::AskServer)
                        } else {
                            arg_type.override_suggestion_providers()
                        },
                        redirect_target,
                        restricted: !satisfies_requirements,
                    },
                };
                proto_nodes.push(node);
            }
        }
    }

    let root_node_index = ROOT_NODE_ID.0.get() - 1;
    let packet = CCommands::new(proto_nodes.into(), VarInt(root_node_index as i32));
    player.try_send_client_packet(&packet);
}

struct BuilderContext<'a> {
    enum_values: &'a mut IndexSet<String, FxBuildHasher>,
    enums: &'a mut Vec<EnumData>,
    soft_enums: &'a mut Vec<SoftEnumData>,
    text_registry_symbols: FxHashSet<u32>,
    source: &'a CommandSource,
    signature_id: NodeId,
    chain_index: u32,
    has_chain: bool,
}

// Mojang's protocol 2225 schema bounds command and chained-subcommand data.
const BEDROCK_MAX_OVERLOADS: usize = 250;
const BEDROCK_MAX_COMMAND_NAME_BYTES: usize = 1000;
const BEDROCK_MAX_CHAIN_TABLES: usize = 16;
const BEDROCK_MAX_CHAIN_RELATIONSHIPS: usize = 32;

// The Bedrock schedule grammar uses a postfix table index without ARG_FLAG_VALID.
const TIME_SUFFIXES: [&str; 3] = ["t", "s", "d"];
const TICKS_POSTFIX: u32 = arg_flags::ARG_FLAG_POSTFIX;
const TEXT_PARAMETER: u32 = arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_STRING;
// Builder-only markers. Strip them before writing the catalog.
const SCORE_HOLDER_ALTERNATIVE: u8 = 0x80;
const ADVANCEMENT_CRITERION_ALTERNATIVE: u8 = 0x40;
const TICKING_AREA_NAME_ALTERNATIVE: u8 = 0x20;
const TIME_ALTERNATIVES: [u32; 4] = [
    arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_INT,
    TICKS_POSTFIX | 1,
    TICKS_POSTFIX | 2,
    TEXT_PARAMETER,
];

pub fn send_bedrock_commands_packet(
    player: &Arc<Player>,
    server: &Arc<Server>,
    dispatcher: &CommandDispatcher,
) {
    let crate::net::ClientPlatform::Bedrock(bedrock_client) = player.client.as_ref() else {
        return;
    };
    let permission = player.permission_lvl.load();
    let source = super::CommandSender::Player(player.clone()).into_source(server);
    let packet = build_bedrock_catalog(dispatcher, &source);
    let values = |name| {
        packet
            .soft_enums
            .iter()
            .find(|choices| choices.enum_name == name)
            .map(|choices| choices.enum_options.as_slice())
    };
    if let Ok(data) = bedrock_client.serialize_packet(&packet)
        && bedrock_client.try_enqueue_command_catalog(
            data,
            server,
            &player.client,
            &CommandCatalogChoices {
                tag_values: values(dynamic::Catalog::TagValues.name()),
                holder_values: values(dynamic::Catalog::ScoreHolders.name()),
                ticking_area_names: values(ticking_area_completions::ENUM_NAME).is_some(),
                plugin_lists: PLUGIN_ENUMS.map(|name| values(name).is_some()),
                permission,
            },
        )
    {
        let world = player.world();
        // A scoreboard change can enqueue a delta while the catalog is being built.
        world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_command_completions(&world, bedrock_client);
        ticking_area_completions::send_current(&world, bedrock_client);
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "builds command and enum references in one pass"
)]
fn build_bedrock_catalog(
    dispatcher: &CommandDispatcher,
    source: &CommandSource,
) -> CAvailableCommands {
    let mut enum_values = IndexSet::default();
    let mut enums: Vec<EnumData> = Vec::new();
    let mut chained_subcommand_values = IndexSet::default();
    let mut chained_subcommand_data = Vec::new();
    let mut soft_enums = dynamic::scoreboard_choices(source);
    let mut commands: Vec<CommandData> = Vec::new();
    let tree_nodes: Vec<&AttachedNode> = dispatcher.tree.iter().collect();

    let root_child_ids: Vec<NodeId> = tree_nodes
        .first()
        .and_then(|n| {
            if let AttachedNode::Root(_) = n {
                Some(n.children_ref().values().copied().collect())
            } else {
                None
            }
        })
        .unwrap_or_default();

    for child_id in root_child_ids {
        let idx = child_id.0.get() - 1;
        let Some(&node) = tree_nodes.get(idx) else {
            continue;
        };
        if !visible_root(node, dispatcher, source) {
            continue;
        }

        let name = match node {
            AttachedNode::Literal(lit) => lit.meta.literal.to_string(),
            AttachedNode::Command(cmd) => cmd.meta.literal.to_string(),
            _ => continue,
        };
        if name.len() > BEDROCK_MAX_COMMAND_NAME_BYTES {
            continue;
        }
        let mut signature = node;
        let mut signature_id = child_id;
        if let Some(redirect) = node.redirect() {
            let Some(target_id) = dispatcher.tree.resolve(redirect) else {
                continue;
            };
            // Aliases parse the target's children. A redirect to the entire command
            // graph has no fixed argument signature.
            if target_id != ROOT_NODE_ID {
                signature_id = target_id;
                signature = &dispatcher.tree[target_id];
                if dispatcher.is_disabled(&signature.name()) {
                    continue;
                }
            }
        }
        let child_ids: Vec<_> = signature.children_ref().values().copied().collect();
        let enum_value_start = enum_values.len();
        let enum_start = enums.len();

        let mut ctx = BuilderContext {
            enum_values: &mut enum_values,
            enums: &mut enums,
            soft_enums: &mut soft_enums,
            text_registry_symbols: FxHashSet::default(),
            source,
            signature_id,
            chain_index: chained_subcommand_data.len() as u32,
            has_chain: false,
        };

        let mut overloads = build_overloads_from_attached_nodes(
            &tree_nodes,
            &child_ids,
            node.command().is_some(),
            name == "gamerule" && child_id == signature_id,
            &mut ctx,
        );
        if overloads.len() > BEDROCK_MAX_OVERLOADS {
            overloads::merge_literal_overloads(&mut overloads, &mut ctx);
        }
        let mut command_data_chained_subcommand_indexes = Vec::new();
        if overloads.len() > BEDROCK_MAX_OVERLOADS {
            if let Some(projected) = overloads::project_overflow_overloads(&overloads, &mut ctx) {
                overloads = projected;
            } else {
                ctx.enum_values.truncate(enum_value_start);
                ctx.enums.truncate(enum_start);
                overloads = vec![raw_bedrock_overload(node.command().is_some())];
            }
        } else {
            add_parameter_overloads(&mut overloads, &mut ctx);
            if ctx.has_chain {
                let chained_value_start = chained_subcommand_values.len();
                let chain = (chained_subcommand_data.len() < BEDROCK_MAX_CHAIN_TABLES
                    && name.len() + "_chained".len() <= BEDROCK_MAX_COMMAND_NAME_BYTES)
                    .then(|| {
                        build_chained_subcommand(
                            &name,
                            &mut overloads,
                            &ctx,
                            &mut chained_subcommand_values,
                        )
                    });
                if let Some(chain) = chain
                    && chain.subcommand_values.len() <= BEDROCK_MAX_CHAIN_RELATIONSHIPS
                {
                    command_data_chained_subcommand_indexes.push(ctx.chain_index);
                    chained_subcommand_data.push(chain);
                } else {
                    chained_subcommand_values.truncate(chained_value_start);
                    for overload in &mut overloads {
                        overload.is_chaining = false;
                        for param in &mut overload.parameter_data {
                            if param.parse_symbol & arg_flags::ARG_FLAG_CHAINED_COMMAND != 0 {
                                param.parse_symbol =
                                    arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_RAW_TEXT;
                                param.options = 0;
                            }
                        }
                    }
                }
            }
        }
        add_completion_overloads(
            &mut overloads,
            &mut ctx,
            SCORE_HOLDER_ALTERNATIVE,
            dynamic::Catalog::ScoreHolders,
        );
        add_completion_overloads(
            &mut overloads,
            &mut ctx,
            ADVANCEMENT_CRITERION_ALTERNATIVE,
            dynamic::Catalog::AdvancementCriteria,
        );
        add_completion_overloads(
            &mut overloads,
            &mut ctx,
            TICKING_AREA_NAME_ALTERNATIVE,
            dynamic::Catalog::TickingAreaNames,
        );

        if name == "plugin" {
            plugin::attach(&mut overloads, &mut ctx);
        }

        commands.push(CommandData {
            name,
            description: String::new(),
            flags: 0,
            permission_level: CommandPermissionLevel::Any.into(),
            alias_enum: -1,
            command_data_chained_subcommand_indexes,
            overloads,
        });
    }

    CAvailableCommands {
        enum_values: enum_values.into_iter().collect(),
        chained_subcommand_values: chained_subcommand_values.into_iter().collect(),
        post_fixes: TIME_SUFFIXES.into_iter().map(str::to_owned).collect(),
        chained_subcommand_data,
        enum_data: enums,
        commands,
        soft_enums,
        constraints: Vec::new(),
    }
}

fn parameter_alternatives(symbol: u32, registry_symbols: &FxHashSet<u32>) -> &'static [u32] {
    if symbol == TICKS_POSTFIX {
        // The free-text form also accepts a fractional value before a suffix.
        &TIME_ALTERNATIVES
    } else if registry_symbols.contains(&symbol) {
        &[TEXT_PARAMETER]
    } else {
        &[]
    }
}

fn add_parameter_overloads(overloads: &mut Vec<OverloadData>, ctx: &mut BuilderContext<'_>) {
    if !expand_parameter_overloads(overloads, |param| {
        parameter_alternatives(param.parse_symbol, &ctx.text_registry_symbols)
    }) {
        use_open_parameters(overloads, ctx);
    }
}

fn expand_parameter_overloads<'a>(
    overloads: &mut Vec<OverloadData>,
    alternatives: impl Fn(&ParamData) -> &'a [u32],
) -> bool {
    let overload_count = overloads.iter().try_fold(0usize, |count, overload| {
        let variants = overload
            .parameter_data
            .iter()
            .try_fold(1usize, |variants, param| {
                variants.checked_mul(1 + alternatives(param).len())
            })?;
        let total = count.checked_add(variants)?;
        (total <= BEDROCK_MAX_OVERLOADS).then_some(total)
    });
    let Some(overload_count) = overload_count else {
        return false;
    };
    if overload_count == overloads.len() {
        return true;
    }

    let mut extra_overloads = Vec::with_capacity(overload_count - overloads.len());
    for overload in overloads.iter() {
        let start = extra_overloads.len();
        for (index, param) in overload.parameter_data.iter().enumerate() {
            let end = extra_overloads.len();
            let alternate = |params: &[ParamData], parse_symbol| {
                let mut parameter_data = params.to_vec();
                parameter_data[index].parse_symbol = parse_symbol;
                parameter_data[index].options = 0;
                OverloadData {
                    is_chaining: overload.is_chaining,
                    parameter_data,
                }
            };
            for &symbol in alternatives(param) {
                extra_overloads.push(alternate(&overload.parameter_data, symbol));
                for variant in start..end {
                    extra_overloads
                        .push(alternate(&extra_overloads[variant].parameter_data, symbol));
                }
            }
        }
    }
    overloads.extend(extra_overloads);
    true
}

fn add_completion_overloads(
    overloads: &mut Vec<OverloadData>,
    ctx: &mut BuilderContext<'_>,
    marker: u8,
    catalog: dynamic::Catalog,
) {
    if overloads
        .iter()
        .flat_map(|overload| &overload.parameter_data)
        .all(|param| param.options & marker == 0)
    {
        return;
    }
    let soft_enum_start = ctx.soft_enums.len();
    let choice = [bedrock_catalog_symbol(ctx, catalog)];
    if !expand_parameter_overloads(overloads, |param| {
        if param.options & marker != 0 {
            &choice
        } else {
            &[]
        }
    }) {
        // Keep the native grammar when a custom command leaves no room for alternatives.
        ctx.soft_enums.truncate(soft_enum_start);
    }
    for param in overloads
        .iter_mut()
        .flat_map(|overload| &mut overload.parameter_data)
    {
        param.options &= !marker;
    }
}

fn use_open_parameters(overloads: &mut [OverloadData], ctx: &mut BuilderContext<'_>) {
    let hard_flags = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM;
    for overload in overloads {
        for param in &mut overload.parameter_data {
            if param.parse_symbol == TICKS_POSTFIX {
                param.parse_symbol = TEXT_PARAMETER;
                continue;
            }
            if !ctx.text_registry_symbols.contains(&param.parse_symbol) {
                continue;
            }
            // Soft enums keep all registry suggestions and allow free-form input.
            let registry = &ctx.enums[(param.parse_symbol & !hard_flags) as usize];
            let enum_name = format!("SculithOpen_{}", registry.name);
            let index = ctx
                .soft_enums
                .iter()
                .position(|data| data.enum_name == enum_name)
                .unwrap_or_else(|| {
                    ctx.soft_enums.push(SoftEnumData {
                        enum_name,
                        enum_options: registry
                            .values
                            .iter()
                            .map(|&value| ctx.enum_values[value as usize].clone())
                            .collect(),
                    });
                    ctx.soft_enums.len() - 1
                });
            param.parse_symbol =
                arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | index as u32;
            param.options = 0;
        }
    }
}

fn raw_bedrock_overload(is_optional: bool) -> OverloadData {
    OverloadData {
        is_chaining: false,
        parameter_data: vec![ParamData {
            name: "arguments".into(),
            parse_symbol: arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_RAW_TEXT,
            is_optional,
            options: 0,
        }],
    }
}

fn build_gamerule_overloads(
    tree: &[&AttachedNode],
    child_ids: &[NodeId],
    ctx: &mut BuilderContext,
) -> Option<Vec<OverloadData>> {
    let mut names = Vec::with_capacity(child_ids.len());
    let mut boolean_names = Vec::new();
    let mut integer_names = Vec::new();
    for id in child_ids {
        let branch = *tree.get(id.0.get() - 1)?;
        if !branch.requirements().evaluate(ctx.source) {
            continue;
        }
        let AttachedNode::Literal(rule) = branch else {
            return None;
        };
        let mut children = rule.children.values();
        let value = *tree.get(children.next()?.0.get() - 1)?;
        let AttachedNode::Argument(argument) = value else {
            return None;
        };
        // Let the general builder advertise extended rule branches and custom
        // setter permissions when they differ from the stock getter/setter shape.
        if children.next().is_some()
            || rule.redirect.is_some()
            || rule.owned.command.is_none()
            || argument.meta.name != "value"
            || value.redirect().is_some()
            || value.command().is_none()
            || !value.children_ref().is_empty()
            || !value.requirements().evaluate(ctx.source)
        {
            return None;
        }
        let setter_names = match argument.meta.argument_type.client_side_parser() {
            ArgumentType::Bool => &mut boolean_names,
            ArgumentType::Integer { .. } => &mut integer_names,
            _ => return None,
        };
        let name = rule.meta.literal.to_string();
        setter_names.push(name.clone());
        names.push(name);
    }
    if names.is_empty() {
        return None;
    }

    // Query any permitted rule. Group setters by the argument that their parser accepts.
    let rule = |parse_symbol| ParamData {
        name: "rule".into(),
        parse_symbol,
        is_optional: false,
        options: 0,
    };
    let mut overloads = vec![OverloadData {
        is_chaining: false,
        parameter_data: vec![rule(bedrock_enum_symbol(ctx, "GameRule", &names))],
    }];
    for (name, rules, boolean) in [
        ("BooleanGameRule", boolean_names, true),
        ("IntegerGameRule", integer_names, false),
    ] {
        if rules.is_empty() {
            continue;
        }
        let rule_symbol = bedrock_enum_symbol(ctx, name, &rules);
        let value_symbol = if boolean {
            bedrock_boolean_symbol(ctx)
        } else {
            arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_INT
        };
        overloads.push(OverloadData {
            is_chaining: false,
            parameter_data: vec![
                rule(rule_symbol),
                ParamData {
                    name: "value".into(),
                    parse_symbol: value_symbol,
                    is_optional: false,
                    options: 0,
                },
            ],
        });
    }
    Some(overloads)
}

fn build_chained_subcommand(
    name: &str,
    overloads: &mut [OverloadData],
    ctx: &BuilderContext,
    names: &mut IndexSet<String, FxBuildHasher>,
) -> ChainedSubcommandData {
    let mut relationships: Vec<ChainedSubcommandRelationship> = Vec::new();
    for overload in overloads {
        overload.is_chaining = true;
        let Some(first) = overload.parameter_data.first_mut() else {
            continue;
        };
        let Some(enum_index) = bedrock_literal_enum_index(first, ctx) else {
            continue;
        };
        first.name = "subcommand".into();
        // Literal parameters map to one fixed enum value. The chain table links
        // each subcommand name to that parameter's enum index.
        let enum_value = ctx.enums[enum_index as usize].values[0];
        let label = &ctx.enum_values[enum_value as usize];
        let index = VarUInt(ensure_enum_value(names, label));
        if relationships.iter().all(|value| value.index != index) {
            relationships.push(ChainedSubcommandRelationship {
                index,
                value: VarUInt(enum_index),
            });
        }
    }
    ChainedSubcommandData {
        name: format!("{name}_chained"),
        subcommand_values: relationships,
    }
}

fn build_overloads_from_attached_nodes(
    tree: &[&AttachedNode],
    child_ids: &[NodeId],
    is_root_executable: bool,
    is_gamerule: bool,
    ctx: &mut BuilderContext,
) -> Vec<OverloadData> {
    if is_gamerule
        && !is_root_executable
        && let Some(overloads) = build_gamerule_overloads(tree, child_ids, ctx)
    {
        return overloads;
    }

    let mut overloads = Vec::new();
    collect_overloads_from_attached(tree, child_ids, &[], &mut overloads, ctx);
    if is_root_executable || overloads.is_empty() {
        add_executable_prefix(&mut overloads, 0, Vec::new());
    }
    overloads
}

// Bedrock can stop completing at a shorter, already executable overload. Advertise
// its continuations with optional tails, but never make a required suffix skippable.
fn add_executable_prefix(overloads: &mut Vec<OverloadData>, start: usize, prefix: Vec<ParamData>) {
    let mut covered = false;
    for child in &mut overloads[start..] {
        if let [next, rest @ ..] = &mut child.parameter_data[prefix.len()..]
            && rest.iter().all(|arg| arg.is_optional)
        {
            next.is_optional = true;
            covered = true;
        }
    }
    if !covered {
        overloads.insert(
            start,
            OverloadData {
                is_chaining: false,
                parameter_data: prefix,
            },
        );
    }
}

fn collect_overloads_from_attached(
    tree: &[&AttachedNode],
    child_ids: &[NodeId],
    current_params: &[ParamData],
    overloads: &mut Vec<OverloadData>,
    ctx: &mut BuilderContext,
) {
    for &child_id in child_ids {
        let idx = child_id.0.get() - 1;
        let Some(node) = tree.get(idx) else { continue };
        if !node.requirements().evaluate(ctx.source) {
            continue;
        }

        let mut params = current_params.to_vec();
        match node {
            AttachedNode::Literal(lit) => {
                params.push(bedrock_literal_parameter(&lit.meta.literal, ctx));
            }
            AttachedNode::Command(cmd) => {
                params.push(bedrock_literal_parameter(&cmd.meta.literal, ctx));
            }
            AttachedNode::Argument(arg) => {
                append_attached_bedrock_argument(&mut params, arg, ctx);
            }
            AttachedNode::Root(_) => continue,
        }
        let executable = node.command().is_some();
        let redirect = node.redirect();
        let chains = redirect == Some(Redirection::Local(ctx.signature_id))
            && bedrock_literal_enum_index(&params[0], ctx).is_some();
        match redirect {
            Some(Redirection::Root) => {
                params.push(ParamData {
                    name: "command".into(),
                    parse_symbol: arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_COMMAND,
                    is_optional: executable,
                    options: param_options::HAS_SEMANTIC_CONSTRAINT,
                });
                overloads.push(OverloadData {
                    is_chaining: false,
                    parameter_data: params,
                });
            }
            _ if chains => {
                ctx.has_chain = true;
                params.push(ParamData {
                    name: "chainedCommand".into(),
                    parse_symbol: arg_flags::ARG_FLAG_VALID
                        | arg_flags::ARG_FLAG_CHAINED_COMMAND
                        | ctx.chain_index,
                    is_optional: executable,
                    options: param_options::AS_CHAINED_COMMAND,
                });
                overloads.push(OverloadData {
                    is_chaining: true,
                    parameter_data: params,
                });
            }
            _ => {
                let children: Vec<_> = node.children_ref().values().copied().collect();
                let start = overloads.len();
                collect_overloads_from_attached(tree, &children, &params, overloads, ctx);
                if executable {
                    add_executable_prefix(overloads, start, params);
                }
            }
        }
    }
}

fn append_attached_bedrock_argument(
    params: &mut Vec<ParamData>,
    arg: &ArgumentAttachedNode,
    ctx: &mut BuilderContext<'_>,
) {
    let argument = &arg.meta.argument_type;
    if argument.as_any().is::<TagNameArgumentType>() && supports_current_bedrock_catalog(ctx.source)
    {
        params.push(ParamData {
            name: arg.meta.name.to_string(),
            parse_symbol: bedrock_catalog_symbol(ctx, dynamic::Catalog::TagValues),
            is_optional: false,
            options: 0,
        });
        return;
    }
    let alternative = if argument.as_any().is::<AdvancementCriterionArgumentType>() {
        ADVANCEMENT_CRITERION_ALTERNATIVE
    } else if argument.as_any().is::<TickingAreaNameArgumentType>() {
        TICKING_AREA_NAME_ALTERNATIVE
    } else {
        0
    };
    if alternative != 0 && supports_current_bedrock_catalog(ctx.source) {
        params.push(ParamData {
            name: arg.meta.name.to_string(),
            parse_symbol: bedrock_param_type(&argument.client_side_parser(), ctx),
            is_optional: false,
            options: alternative,
        });
        return;
    }
    let client_parser = argument.client_side_parser();
    let catalog = if matches!(
        argument.override_suggestion_providers(),
        Some(SuggestionProviders::AvailableSounds)
    ) {
        Some(("SoundEvent", sound_event_choices()))
    } else if argument.as_any().is::<TemplateNameArgumentType>() {
        Some(("StructureTemplate", registry::structure_templates()))
    } else if argument.as_any().is::<TeamColorArgumentType>() {
        Some(registry::named_colors())
    } else {
        registry::custom_choices(&client_parser, argument.as_any())
    };
    append_bedrock_argument(params, &arg.meta.name, &client_parser, catalog, ctx);
}

fn supports_current_bedrock_catalog(source: &CommandSource) -> bool {
    if let super::CommandSender::Player(player) = &source.output
        && let crate::net::ClientPlatform::Bedrock(client) = player.client.as_ref()
    {
        client.is_current_protocol()
    } else {
        true
    }
}

fn append_bedrock_argument(
    params: &mut Vec<ParamData>,
    name: &str,
    argument: &ArgumentType,
    catalog: Option<(&'static str, &'static [String])>,
    ctx: &mut BuilderContext,
) {
    let names: &[&str] = match argument {
        ArgumentType::Rotation => &["yaw", "pitch"],
        ArgumentType::ColumnPos | ArgumentType::Vec2 => &["x", "z"],
        _ => std::slice::from_ref(&name),
    };
    let fixed = catalog.or_else(|| registry::choices(argument));
    let (parse_symbol, options) = if let Some((name, choices)) = fixed {
        let symbol = if matches!(argument, ArgumentType::Dimension)
            && ctx.enums.iter().all(|entry| entry.name != name)
        {
            bedrock_enum_symbol(ctx, name, &registry::dimensions(ctx.source))
        } else {
            bedrock_enum_symbol(ctx, name, choices)
        };
        let is_block_or_item = matches!(
            argument,
            ArgumentType::BlockState
                | ArgumentType::BlockPredicate
                | ArgumentType::ItemStack
                | ArgumentType::ItemPredicate
        );
        if is_block_or_item
            || matches!(
                name,
                "SoundEvent" | "PlacedFeature" | "TemplatePool" | "StructureTemplate"
            )
            || matches!(
                argument,
                ArgumentType::Particle
                    | ArgumentType::Dimension
                    | ArgumentType::Swizzle
                    | ArgumentType::Color
            )
        {
            ctx.text_registry_symbols.insert(symbol);
        }
        let options = if is_block_or_item {
            param_options::HAS_SEMANTIC_CONSTRAINT
        } else {
            0
        };
        (symbol, options)
    } else if let Some(kind) = dynamic::completion(argument) {
        (
            arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | kind as u32,
            0,
        )
    } else if let Some(kind) = dynamic::catalog(argument) {
        (bedrock_catalog_symbol(ctx, kind), 0)
    } else {
        (bedrock_param_type(argument, ctx), 0)
    };
    let options = if matches!(argument, ArgumentType::ScoreHolder { .. })
        && supports_current_bedrock_catalog(ctx.source)
    {
        options | SCORE_HOLDER_ALTERNATIVE
    } else {
        options
    };
    params.extend(names.iter().map(|&name| ParamData {
        name: name.to_owned(),
        parse_symbol,
        is_optional: false,
        options,
    }));
}

fn bedrock_catalog_symbol(ctx: &mut BuilderContext<'_>, kind: dynamic::Catalog) -> u32 {
    let index = ctx
        .soft_enums
        .iter()
        .position(|data| data.enum_name == kind.name())
        .unwrap_or_else(|| {
            ctx.soft_enums.push(kind.choices(ctx.source));
            ctx.soft_enums.len() - 1
        });
    arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | index as u32
}

fn bedrock_literal_parameter(name: &str, ctx: &mut BuilderContext) -> ParamData {
    ParamData {
        name: name.to_string(),
        parse_symbol: bedrock_enum_symbol(ctx, &format!("SubCommand_{name}"), &[name]),
        is_optional: false,
        options: 0,
    }
}

fn bedrock_literal_enum_index(param: &ParamData, ctx: &BuilderContext) -> Option<u32> {
    let flags = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM;
    if param.parse_symbol & flags != flags {
        return None;
    }
    let index = param.parse_symbol & !flags;
    let data = ctx.enums.get(index as usize)?;
    (data.name.starts_with("SubCommand_") && data.values.len() == 1).then_some(index)
}

fn bedrock_boolean_symbol(ctx: &mut BuilderContext) -> u32 {
    bedrock_enum_symbol(ctx, "Boolean", &["true", "false"])
}

fn bedrock_enum_symbol(ctx: &mut BuilderContext, name: &str, values: &[impl AsRef<str>]) -> u32 {
    let index = ensure_command_enum(ctx.enums, ctx.enum_values, name, values);
    arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM | index as u32
}

fn ensure_enum_value(enum_values: &mut IndexSet<String, FxBuildHasher>, value: &str) -> u32 {
    enum_values
        .get_index_of(value)
        .unwrap_or_else(|| enum_values.insert_full(value.to_owned()).0) as u32
}

fn ensure_command_enum(
    enums: &mut Vec<EnumData>,
    enum_values: &mut IndexSet<String, FxBuildHasher>,
    name: &str,
    values: &[impl AsRef<str>],
) -> usize {
    if let Some(pos) = enums.iter().position(|e| e.name == name) {
        return pos;
    }

    enums.push(EnumData {
        name: name.to_string(),
        values: values
            .iter()
            .map(|val| ensure_enum_value(enum_values, val.as_ref()))
            .collect(),
    });

    enums.len() - 1
}

fn bedrock_param_type(arg: &ArgumentType, ctx: &mut BuilderContext) -> u32 {
    let base = match arg {
        ArgumentType::Integer { .. } | ArgumentType::Long { .. } => arg_types::ARG_TYPE_INT,
        ArgumentType::Time { .. } => return TICKS_POSTFIX,
        ArgumentType::Float { .. } | ArgumentType::Double { .. } => arg_types::ARG_TYPE_FLOAT,
        ArgumentType::Bool => return bedrock_boolean_symbol(ctx),
        ArgumentType::ScoreHolder { flags }
            if flags & ArgumentType::SCORE_HOLDER_FLAG_ALLOW_MULTIPLE != 0 =>
        {
            arg_types::ARG_TYPE_WILDCARD_TARGET
        }
        ArgumentType::Entity { .. }
        | ArgumentType::GameProfile
        | ArgumentType::ScoreHolder { .. } => arg_types::ARG_TYPE_TARGET,
        ArgumentType::BlockPos => arg_types::ARG_TYPE_BLOCK_POS,
        ArgumentType::Vec3 => arg_types::ARG_TYPE_ENTITY_POS,
        ArgumentType::ColumnPos
        | ArgumentType::Vec2
        | ArgumentType::Rotation
        | ArgumentType::Angle => arg_types::ARG_TYPE_VALUE,
        ArgumentType::String(StringProtoArgBehavior::GreedyPhrase) => arg_types::ARG_TYPE_RAW_TEXT,
        ArgumentType::Message => arg_types::ARG_TYPE_MESSAGE,
        ArgumentType::IntRange | ArgumentType::FloatRange => arg_types::ARG_TYPE_INT_RANGE,
        ArgumentType::Component
        | ArgumentType::Style
        | ArgumentType::NbtCompound
        | ArgumentType::NbtTag
        | ArgumentType::NbtPath => arg_types::ARG_TYPE_JSON,
        ArgumentType::Operation => arg_types::ARG_TYPE_OPERATOR,
        // Default to STRING for non-converted types as it's the most compatible fallback.
        _ => arg_types::ARG_TYPE_STRING,
    };
    base | arg_flags::ARG_FLAG_VALID
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io;

    use sculith_command::{
        argument_builder::{ArgumentBuilder, argument, command, literal},
        argument_types::{
            argument_type::ArgumentType as ServerArgumentType,
            coordinates::swizzle::SwizzleArgumentType, core::bool::BoolArgumentType,
        },
        context::command_context::CommandContext,
        string_reader::StringReader,
    };
    use sculith_data::item::Item;
    use sculith_util::PermissionLvl;

    use crate::{
        command::CommandSender,
        net::bedrock::{BedrockClient, play_input_session},
    };

    use super::*;

    fn advertised<'a>(catalog: &'a CAvailableCommands, name: &str) -> io::Result<&'a CommandData> {
        catalog
            .commands
            .iter()
            .find(|command| command.name == name)
            .ok_or_else(|| io::Error::other(format!("missing Bedrock command {name}")))
    }

    fn choices(catalog: &CAvailableCommands, symbol: u32) -> BTreeSet<&str> {
        let flags = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM;
        assert_eq!(symbol & flags, flags);
        catalog.enum_data[(symbol & !flags) as usize]
            .values
            .iter()
            .map(|&value| catalog.enum_values[value as usize].as_str())
            .collect()
    }

    fn assert_give_item_suggestions(stock: &CAvailableCommands) -> io::Result<()> {
        let give = advertised(stock, "give")?;
        let value = arg_flags::ARG_FLAG_VALID;
        let mut shapes = BTreeSet::new();
        for overload in &give.overloads {
            let [target, item, rest @ ..] = overload.parameter_data.as_slice() else {
                return Err(io::Error::other("expected target and item arguments"));
            };
            assert_eq!(target.parse_symbol, value | arg_types::ARG_TYPE_TARGET);
            assert_eq!(item.name, "item");
            assert!(!item.is_optional);
            let typed = item.parse_symbol != value | arg_types::ARG_TYPE_STRING;
            if typed {
                assert_eq!(item.options, param_options::HAS_SEMANTIC_CONSTRAINT);
                let names = choices(stock, item.parse_symbol);
                let (_, all_items) = registry::choices(&ArgumentType::ItemStack)
                    .ok_or_else(|| io::Error::other("missing item registry"))?;
                assert_eq!(names, all_items.iter().map(String::as_str).collect());
                assert!(names.contains("diamond_sword") && names.contains("minecraft:bricks"));
                assert!(names.iter().all(|name| {
                    Item::from_registry_key(name).is_some()
                        || crate::command::bedrock_aliases::resolve(
                            sculith_data::tag::RegistryKey::Item,
                            name,
                        )
                        .and_then(Item::from_registry_key)
                        .is_some()
                }));
            } else {
                assert_eq!(item.options, 0);
            }
            if let [count] = rest {
                assert_eq!(count.name, "count");
                assert_eq!(count.parse_symbol, value | arg_types::ARG_TYPE_INT);
                assert!(count.is_optional);
            } else {
                assert!(rest.is_empty());
            }
            assert!(shapes.insert((typed, rest.len())));
        }
        assert_eq!(shapes, BTreeSet::from([(false, 1), (true, 1)]));
        assert_eq!(
            stock
                .enum_data
                .iter()
                .filter(|data| data.name == "Item")
                .count(),
            1
        );
        Ok(())
    }

    fn assert_coordinate_suggestions(
        stock: &CAvailableCommands,
        execute: &CommandData,
    ) -> io::Result<()> {
        let relative_value = arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_VALUE;
        assert!(execute.overloads.iter().any(|overload| {
            let [rotated, yaw, pitch, chain] = overload.parameter_data.as_slice() else {
                return false;
            };
            rotated.name == "subcommand"
                && choices(stock, rotated.parse_symbol).contains("rotated")
                && (yaw.name.as_str(), pitch.name.as_str()) == ("yaw", "pitch")
                && [yaw, pitch].iter().all(|param| {
                    param.parse_symbol == relative_value && !param.is_optional && param.options == 0
                })
                && chain.parse_symbol & arg_flags::ARG_FLAG_CHAINED_COMMAND != 0
                && chain.options == param_options::AS_CHAINED_COMMAND
                && !chain.is_optional
        }));

        let spreadplayers = advertised(stock, "spreadplayers")?;
        assert!(spreadplayers.overloads.iter().all(|overload| {
            matches!(overload.parameter_data.as_slice(), [x, z, ..]
                if (x.name.as_str(), z.name.as_str()) == ("x", "z")
                    && x.parse_symbol == relative_value && z.parse_symbol == relative_value
                    && !x.is_optional && !z.is_optional)
        }));
        let forceload = advertised(stock, "forceload")?;
        for (subcommand, axes) in [
            ("query", &["x", "z"][..]),
            ("add", &["x", "z", "x", "z"][..]),
        ] {
            assert!(forceload.overloads.iter().any(|overload| {
                let [literal, coordinates @ ..] = overload.parameter_data.as_slice() else {
                    return false;
                };
                literal.name == subcommand
                    && coordinates
                        .iter()
                        .map(|param| param.name.as_str())
                        .eq(axes.iter().copied())
                    && coordinates
                        .iter()
                        .all(|param| param.parse_symbol == relative_value)
            }));
        }
        Ok(())
    }

    fn assert_align_suggestions(
        stock: &CAvailableCommands,
        execute: &CommandData,
        chain_index: u32,
    ) -> io::Result<()> {
        let enum_flags = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM;
        let swizzle_index = stock
            .enum_data
            .iter()
            .position(|data| data.name == "SculithSwizzle")
            .ok_or_else(|| io::Error::other("missing Bedrock swizzle choices"))?;
        let swizzle_symbol = enum_flags | swizzle_index as u32;
        let expected = BTreeSet::from([
            "x", "xy", "xyz", "xz", "xzy", "y", "yx", "yxz", "yz", "yzx", "z", "zx", "zxy", "zy",
            "zyx",
        ]);
        assert_eq!(choices(stock, swizzle_symbol), expected);
        for axes in expected {
            let mut reader = StringReader::new(axes);
            assert!(
                ServerArgumentType::<CommandSource>::parse(&SwizzleArgumentType, &mut reader)
                    .is_ok()
            );
            assert!(!reader.can_read_char());
        }

        let chain_symbol =
            arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_CHAINED_COMMAND | chain_index;
        let mut axes_symbols = BTreeSet::new();
        for overload in execute.overloads.iter().filter(|overload| {
            overload.parameter_data.first().is_some_and(|param| {
                param.name == "subcommand" && choices(stock, param.parse_symbol).contains("align")
            })
        }) {
            let [align, axes, chain] = overload.parameter_data.as_slice() else {
                return Err(io::Error::other("expected align, axes and chained command"));
            };
            assert!(overload.is_chaining);
            assert_eq!(
                choices(stock, align.parse_symbol),
                BTreeSet::from(["align"])
            );
            assert_eq!(
                (axes.name.as_str(), axes.is_optional, axes.options),
                ("axes", false, 0)
            );
            assert_eq!(chain.parse_symbol, chain_symbol);
            assert!(!chain.is_optional);
            assert_eq!(chain.options, param_options::AS_CHAINED_COMMAND);
            assert!(axes_symbols.insert(axes.parse_symbol));
        }
        assert_eq!(
            axes_symbols,
            BTreeSet::from([TEXT_PARAMETER, swizzle_symbol])
        );
        Ok(())
    }

    fn assert_named_color_suggestions(stock: &CAvailableCommands) -> io::Result<()> {
        let mut color_tables = stock
            .enum_data
            .iter()
            .enumerate()
            .filter(|(_, table)| table.name == "SculithNamedColors");
        let (index, table) = color_tables
            .next()
            .ok_or_else(|| io::Error::other("missing Bedrock named colors"))?;
        assert!(color_tables.next().is_none());
        let symbol = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM | index as u32;
        let names = choices(stock, symbol);
        assert_eq!(names.len(), 16);
        assert!(
            table
                .values
                .iter()
                .map(|&value| stock.enum_values[value as usize].as_str())
                .eq(names.iter().copied())
        );
        for name in names {
            let mut reader = StringReader::new(name);
            assert!(
                ServerArgumentType::<CommandSource>::parse(&TeamColorArgumentType, &mut reader)
                    .is_ok()
            );
            assert!(!reader.can_read_char());
        }

        for (command, target_arg, color_arg) in
            [("team", "team", "value"), ("waypoint", "waypoint", "color")]
        {
            let command = advertised(stock, command)?;
            let finals: Vec<_> = command
                .overloads
                .iter()
                .filter_map(|overload| {
                    let [modify, target, color, last] = overload.parameter_data.as_slice() else {
                        return None;
                    };
                    ((
                        modify.name.as_str(),
                        target.name.as_str(),
                        color.name.as_str(),
                    ) == ("modify", target_arg, "color"))
                        .then_some(last)
                })
                .collect();
            assert_eq!(finals.len(), 3);
            assert!(
                finals
                    .iter()
                    .all(|param| !param.is_optional && param.options == 0)
            );
            let reset = finals
                .iter()
                .find(|param| param.name == "reset")
                .ok_or_else(|| io::Error::other("missing Bedrock color reset route"))?;
            assert_eq!(
                choices(stock, reset.parse_symbol),
                BTreeSet::from(["reset"])
            );
            let color_symbols: BTreeSet<_> = finals
                .into_iter()
                .filter(|param| param.name == color_arg)
                .map(|param| param.parse_symbol)
                .collect();
            assert_eq!(color_symbols, BTreeSet::from([TEXT_PARAMETER, symbol]));
        }
        let waypoint = advertised(stock, "waypoint")?;
        assert!(waypoint.overloads.iter().any(|overload| {
            matches!(overload.parameter_data.as_slice(), [modify, target, color, hex, value]
                if (modify.name.as_str(), target.name.as_str(), color.name.as_str(), hex.name.as_str(), value.name.as_str())
                    == ("modify", "waypoint", "color", "hex", "color")
                    && value.parse_symbol == TEXT_PARAMETER && !value.is_optional && value.options == 0)
        }));
        assert_eq!(
            stock
                .commands
                .iter()
                .filter(|command| {
                    command.overloads.iter().any(|overload| {
                        overload
                            .parameter_data
                            .iter()
                            .any(|param| param.parse_symbol == symbol)
                    })
                })
                .map(|command| command.name.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["team", "waypoint"])
        );
        Ok(())
    }

    fn assert_time_suggestions(stock: &CAvailableCommands) -> io::Result<()> {
        assert_eq!(stock.post_fixes, ["t", "s", "d"]);
        let expected = BTreeSet::from([
            arg_flags::ARG_FLAG_POSTFIX,
            arg_flags::ARG_FLAG_POSTFIX | 1,
            arg_flags::ARG_FLAG_POSTFIX | 2,
            arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_INT,
            arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_STRING,
        ]);
        let schedule = advertised(stock, "schedule")?;
        let time_symbols = schedule
            .overloads
            .iter()
            .flat_map(|overload| &overload.parameter_data)
            .filter(|param| param.name == "time")
            .map(|param| param.parse_symbol)
            .collect::<BTreeSet<_>>();
        assert_eq!(time_symbols, expected);

        let title = advertised(stock, "title")?;
        let combinations: BTreeSet<_> = title
            .overloads
            .iter()
            .filter_map(|overload| {
                let [.., fade_in, stay, fade_out] = overload.parameter_data.as_slice() else {
                    return None;
                };
                (fade_in.name == "fadeIn" && stay.name == "stay" && fade_out.name == "fadeOut")
                    .then_some([
                        fade_in.parse_symbol,
                        stay.parse_symbol,
                        fade_out.parse_symbol,
                    ])
            })
            .collect();
        assert_eq!(combinations.len(), expected.len().pow(3));
        assert!(
            combinations
                .iter()
                .flatten()
                .all(|symbol| expected.contains(symbol))
        );
        Ok(())
    }

    fn assert_registry_suggestions(stock: &CAvailableCommands) -> io::Result<()> {
        for (name, enum_name, short, qualified) in [
            ("setblock", "Block", "oak_log", "minecraft:oak_log"),
            ("setblock", "Block", "web", "minecraft:web"),
            ("give", "Item", "empty_map", "minecraft:empty_map"),
            (
                "summon",
                "EntityType",
                "ender_crystal",
                "minecraft:ender_crystal",
            ),
            ("fill", "BlockPredicate", "#logs", "#minecraft:logs"),
            ("clear", "ItemPredicate", "diamond", "minecraft:diamond"),
            ("summon", "EntityType", "cow", "minecraft:cow"),
            ("effect", "Effect", "speed", "minecraft:speed"),
            ("enchant", "Enchant", "sharpness", "minecraft:sharpness"),
            ("execute", "Dimension", "the_end", "minecraft:the_end"),
            ("item", "ItemSlot", "container.0", "weapon.mainhand"),
            (
                "locate",
                "PointOfInterestPredicate",
                "home",
                "#minecraft:village",
            ),
            (
                "playsound",
                "SoundEvent",
                "block.note_block.harp",
                "minecraft:block.note_block.harp",
            ),
            (
                "stopsound",
                "SoundEvent",
                "block.note_block.harp",
                "minecraft:block.note_block.harp",
            ),
        ] {
            let command = advertised(stock, name)?;
            let symbol = command
                .overloads
                .iter()
                .flat_map(|overload| &overload.parameter_data)
                .map(|param| param.parse_symbol)
                .find(|&symbol| {
                    let flags = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM;
                    symbol & flags == flags
                        && stock.enum_data[(symbol & !flags) as usize].name == enum_name
                })
                .ok_or_else(|| io::Error::other(format!("missing {enum_name} in /{name}")))?;
            let names = choices(stock, symbol);
            assert!(names.contains(short) && names.contains(qualified), "{name}");
        }
        Ok(())
    }

    fn assert_sound_and_slot_choices(stock: &CAvailableCommands) -> io::Result<()> {
        let flags = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM;
        let plain_text = arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_STRING;
        for name in ["playsound", "stopsound"] {
            let sound_types: BTreeSet<_> = advertised(stock, name)?
                .overloads
                .iter()
                .flat_map(|overload| &overload.parameter_data)
                .filter(|param| param.name == "sound")
                .map(|param| param.parse_symbol)
                .collect();
            assert_eq!(sound_types.len(), 2);
            assert!(sound_types.contains(&plain_text));
            let symbol = sound_types
                .into_iter()
                .find(|symbol| symbol & flags == flags)
                .ok_or_else(|| io::Error::other("missing sound choices"))?;
            assert_eq!(
                choices(stock, symbol),
                sound_event_choices().iter().map(String::as_str).collect()
            );
        }

        let (_, singles) = registry::choices(&ArgumentType::SlotSource)
            .ok_or_else(|| io::Error::other("missing single item slots"))?;
        let (_, ranges) = registry::choices(&ArgumentType::ItemSlots)
            .ok_or_else(|| io::Error::other("missing item slot ranges"))?;
        assert!(singles.iter().all(|slot| ranges.contains(slot)));
        assert!(singles.iter().all(|slot| !slot.contains('*')));
        assert!(ranges.iter().any(|slot| slot == "enderchest.*"));
        Ok(())
    }

    fn assert_place_choices(stock: &CAvailableCommands) -> io::Result<()> {
        let flags = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM;
        let place = advertised(stock, "place")?;
        for (parameter, catalog, example) in [
            ("feature", "PlacedFeature", "acacia"),
            ("pool", "TemplatePool", "village/plains/houses"),
            ("template", "StructureTemplate", "igloo/top"),
        ] {
            let symbols: BTreeSet<_> = place
                .overloads
                .iter()
                .flat_map(|overload| overload.parameter_data.iter().skip(1))
                .filter(|param| param.name == parameter)
                .map(|param| param.parse_symbol)
                .collect();
            assert_eq!(symbols.len(), 2);
            assert!(symbols.contains(&TEXT_PARAMETER));
            let symbol = symbols
                .into_iter()
                .find(|symbol| symbol & flags == flags)
                .ok_or_else(|| io::Error::other(format!("missing /place {catalog}")))?;
            assert_eq!(stock.enum_data[(symbol & !flags) as usize].name, catalog);
            let names = choices(stock, symbol);
            assert!(names.contains(example));
            assert!(names.contains(format!("minecraft:{example}").as_str()));
            if catalog == "StructureTemplate" {
                let supported =
                    crate::command::argument_types::template::placeable_template_names();
                let mut count = 0;
                for id in supported {
                    assert!(names.contains(id));
                    assert!(names.contains(id.trim_start_matches("minecraft:")));
                    count += 1;
                }
                assert_eq!(names.len(), count * 2);
            }
        }
        assert!(
            place
                .overloads
                .iter()
                .flat_map(|overload| &overload.parameter_data)
                .all(|param| { param.name != "target" || param.parse_symbol == TEXT_PARAMETER })
        );
        Ok(())
    }

    fn assert_dynamic_choices(stock: &CAvailableCommands) -> io::Result<()> {
        let flags = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM;
        for (root, parameter, catalog) in [
            ("function", "name", "FunctionName"),
            ("schedule", "function", "FunctionName"),
            ("advancement", "advancement", "SculithAdvancements"),
            ("recipe", "recipe", "UnlockableRecipeValues"),
            ("loot", "loot_table", "SculithLootTables"),
            ("damage", "damageType", "DamageType"),
        ] {
            let index = stock
                .soft_enums
                .iter()
                .position(|data| data.enum_name == catalog)
                .ok_or_else(|| io::Error::other(format!("missing soft enum {catalog}")))?;
            let symbol = flags | index as u32;
            assert!(advertised(stock, root)?.overloads.iter().any(|overload| {
                overload
                    .parameter_data
                    .iter()
                    .any(|param| param.name == parameter && param.parse_symbol == symbol)
            }));
            if root == "damage" {
                let choices = &stock.soft_enums[index].enum_options;
                assert!(
                    choices
                        .iter()
                        .any(|name| name == "minecraft:bad_respawn_point")
                );
                assert!(choices.iter().any(|name| name == "minecraft:generic"));
            }
        }
        Ok(())
    }

    fn assert_advancement_criteria(stock: &CAvailableCommands, projected: bool) -> io::Result<()> {
        let raw = arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_RAW_TEXT;
        let mut expected = BTreeSet::from([("grant", raw), ("revoke", raw)]);
        let catalog = stock
            .soft_enums
            .iter()
            .enumerate()
            .find(|(_, data)| data.enum_name == dynamic::Catalog::AdvancementCriteria.name());
        assert_eq!(catalog.is_some(), projected);
        if let Some((index, data)) = catalog {
            let builtins: BTreeSet<_> = sculith_data::Advancement::get_advancements_list()
                .iter()
                .flat_map(|advancement| advancement.criteria.iter().copied())
                .collect();
            assert!(builtins.contains("minecraft:blaze"));
            assert!(data.enum_options.iter().map(String::as_str).eq(builtins));
            let symbol = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | index as u32;
            expected.extend([("grant", symbol), ("revoke", symbol)]);
        }

        let mut actual = BTreeSet::new();
        for overload in &advertised(stock, "advancement")?.overloads {
            let [action, _, mode, id, criterion] = overload.parameter_data.as_slice() else {
                continue;
            };
            assert_eq!(criterion.name, "criterion");
            assert_eq!(id.name, "advancement");
            assert_eq!(choices(stock, mode.parse_symbol), BTreeSet::from(["only"]));
            assert_eq!(
                choices(stock, action.parse_symbol),
                BTreeSet::from([action.name.as_str()])
            );
            assert!(criterion.is_optional);
            assert_eq!(criterion.options, 0);
            assert!(actual.insert((action.name.as_str(), criterion.parse_symbol)));
        }
        assert_eq!(actual, expected);
        Ok(())
    }

    fn assert_ticking_area_names(stock: &CAvailableCommands, projected: bool) -> io::Result<()> {
        let projected_catalog = stock
            .soft_enums
            .iter()
            .enumerate()
            .find(|(_, data)| data.enum_name == ticking_area_completions::ENUM_NAME);
        assert_eq!(projected_catalog.is_some(), projected);
        let forms = [("remove", false), ("preload", true)];
        let mut expected = BTreeSet::from(forms.map(|(verb, value)| (verb, value, TEXT_PARAMETER)));
        if let Some((index, data)) = projected_catalog {
            assert!(data.enum_options.is_empty());
            let symbol = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | index as u32;
            expected.extend(forms.map(|(verb, value)| (verb, value, symbol)));
        }
        let mut actual = BTreeSet::new();
        for overload in &advertised(stock, "tickingarea")?.overloads {
            let [verb, name, rest @ ..] = overload.parameter_data.as_slice() else {
                continue;
            };
            if name.name != "name" || !matches!(verb.name.as_str(), "remove" | "preload") {
                continue;
            }
            assert!(!name.is_optional && name.options == 0);
            match rest {
                [] => {}
                [value] => {
                    assert_eq!(value.name, "preload");
                    assert!(value.is_optional);
                    assert_eq!(
                        choices(stock, value.parse_symbol),
                        BTreeSet::from(["false", "true"])
                    );
                }
                _ => return Err(io::Error::other("unexpected ticking area name arguments")),
            }
            assert!(actual.insert((verb.name.as_str(), !rest.is_empty(), name.parse_symbol)));
        }
        assert_eq!(actual, expected);
        Ok(())
    }

    fn assert_tag_suggestions(
        stock: &CAvailableCommands,
        supports_tag_values: bool,
    ) -> io::Result<()> {
        let tag = advertised(stock, "tag")?;
        let mut catalogs = stock.soft_enums.iter().enumerate().filter(|(_, data)| {
            data.enum_name == crate::server::tag_completions::TAG_VALUES_ENUM_NAME
        });
        let symbol = if supports_tag_values {
            let (index, _) = catalogs
                .next()
                .ok_or_else(|| io::Error::other("missing TagValues soft enum"))?;
            arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | index as u32
        } else {
            TEXT_PARAMETER
        };
        assert!(catalogs.next().is_none());
        let mut actions = BTreeSet::new();
        for overload in &tag.overloads {
            let [target, action, rest @ ..] = overload.parameter_data.as_slice() else {
                return Err(io::Error::other("expected /tag target and action"));
            };
            assert_eq!(
                target.parse_symbol,
                arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_TARGET
            );
            assert!(!target.is_optional && !action.is_optional);
            let action_choices = choices(stock, action.parse_symbol);
            assert_eq!(action_choices.len(), 1);
            if action_choices.contains("list") {
                assert!(rest.is_empty());
            } else {
                let [name] = rest else {
                    return Err(io::Error::other("expected /tag name"));
                };
                assert_eq!(name.name, "name");
                assert_eq!(name.parse_symbol, symbol);
                assert!(!name.is_optional);
            }
            actions.extend(action_choices);
        }
        assert_eq!(tag.overloads.len(), 3);
        assert_eq!(actions, BTreeSet::from(["add", "list", "remove"]));
        Ok(())
    }

    fn assert_score_holder_targets(stock: &CAvailableCommands) -> io::Result<()> {
        let target = arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_TARGET;
        let wildcard = arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_WILDCARD_TARGET;
        let (holder_index, holder_choices) = stock
            .soft_enums
            .iter()
            .enumerate()
            .find(|(_, data)| data.enum_name == dynamic::Catalog::ScoreHolders.name())
            .ok_or_else(|| io::Error::other("missing score holder soft enum"))?;
        assert!(holder_choices.enum_options.is_empty());
        let literal =
            arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | holder_index as u32;
        let mut scoreboard_actions = BTreeSet::new();
        let mut literal_actions = BTreeSet::new();
        let mut operation_forms = BTreeSet::new();
        for overload in &advertised(stock, "scoreboard")?.overloads {
            let [category, action, holder, rest @ ..] = overload.parameter_data.as_slice() else {
                continue;
            };
            if category.name != "players" {
                continue;
            }
            assert_eq!(holder.name, "targets");
            let symbol = if action.name == "get" {
                target
            } else {
                wildcard
            };
            assert_eq!((holder.is_optional, holder.options), (false, 0));
            if holder.parse_symbol == literal {
                literal_actions.insert(action.name.as_str());
            } else {
                assert_eq!(holder.parse_symbol, symbol);
                scoreboard_actions.insert(action.name.as_str());
            }
            if action.name == "operation" {
                let source = rest
                    .iter()
                    .find(|param| param.name == "source")
                    .ok_or_else(|| io::Error::other("missing scoreboard operation source"))?;
                assert_eq!((source.is_optional, source.options), (false, 0));
                assert!([wildcard, literal].contains(&source.parse_symbol));
                operation_forms.insert((holder.parse_symbol, source.parse_symbol));
            }
        }
        assert_eq!(
            scoreboard_actions,
            BTreeSet::from([
                "add",
                "enable",
                "get",
                "operation",
                "remove",
                "reset",
                "set"
            ])
        );
        assert_eq!(literal_actions, scoreboard_actions);
        assert_eq!(
            operation_forms,
            BTreeSet::from([
                (wildcard, wildcard),
                (wildcard, literal),
                (literal, wildcard),
                (literal, literal),
            ])
        );

        assert_execute_holder_targets(stock, target, literal)?;
        for (root, name, symbol) in [("team", "members", wildcard), ("op", "targets", target)] {
            let parameters: BTreeSet<_> = advertised(stock, root)?
                .overloads
                .iter()
                .flat_map(|overload| &overload.parameter_data)
                .filter(|param| param.name == name)
                .map(|param| (param.parse_symbol, param.options))
                .collect();
            let mut expected = BTreeSet::from([(symbol, 0)]);
            if root == "team" {
                expected.insert((literal, 0));
            }
            assert_eq!(parameters, expected);
        }
        Ok(())
    }

    fn assert_execute_holder_targets(
        stock: &CAvailableCommands,
        target: u32,
        literal: u32,
    ) -> io::Result<()> {
        let mut execute_actions = BTreeSet::new();
        for overload in &advertised(stock, "execute")?.overloads {
            let [action, condition, holder, rest @ ..] = overload.parameter_data.as_slice() else {
                continue;
            };
            if condition.name != "score" {
                continue;
            }
            assert_eq!(action.name, "subcommand");
            let labels = choices(stock, action.parse_symbol);
            assert_eq!(labels.len(), 1);
            execute_actions.extend(labels.into_iter().map(|label| (label, holder.parse_symbol)));
            assert_eq!(holder.name, "target");
            assert_eq!(holder.options, 0);
            for source in rest.iter().filter(|param| param.name == "source") {
                assert!([target, literal].contains(&source.parse_symbol));
                assert_eq!(source.options, 0);
            }
        }
        assert_eq!(
            execute_actions,
            BTreeSet::from([
                ("if", target),
                ("if", literal),
                ("unless", target),
                ("unless", literal),
            ])
        );
        Ok(())
    }

    fn assert_stock_catalog(stock: &CAvailableCommands) -> io::Result<()> {
        assert!(
            stock
                .commands
                .iter()
                .all(|command| command.overloads.len() <= BEDROCK_MAX_OVERLOADS)
        );
        let mut wire = Vec::new();
        BedrockClient::write_raw_packet(stock, &mut wire)?;
        assert!(wire.len() > 8 * 1024);

        let execute = advertised(stock, "execute")?;
        assert!(execute.overloads.len() > 1);
        assert!(
            execute
                .overloads
                .iter()
                .any(|overload| overload.is_chaining)
        );
        let [chain] = execute.command_data_chained_subcommand_indexes.as_slice() else {
            return Err(io::Error::other("expected the execute chain"));
        };
        let subcommands = &stock.chained_subcommand_data[*chain as usize].subcommand_values;
        for name in ["align", "as", "run"] {
            assert!(subcommands.iter().any(|relationship| {
                stock.chained_subcommand_values[relationship.index.0 as usize] == name
            }));
        }
        assert_align_suggestions(stock, execute, *chain)?;

        let gamerule = advertised(stock, "gamerule")?;
        let [query, set_boolean, set_integer] = gamerule.overloads.as_slice() else {
            return Err(io::Error::other(
                "expected query and two typed gamerule setters",
            ));
        };
        let [rule] = query.parameter_data.as_slice() else {
            return Err(io::Error::other("expected the rule enum argument"));
        };
        let [boolean_rule, boolean_value] = set_boolean.parameter_data.as_slice() else {
            return Err(io::Error::other(
                "expected boolean rule and value arguments",
            ));
        };
        let [integer_rule, integer_value] = set_integer.parameter_data.as_slice() else {
            return Err(io::Error::other(
                "expected integer rule and value arguments",
            ));
        };
        let all_names = choices(stock, rule.parse_symbol);
        let boolean_names = choices(stock, boolean_rule.parse_symbol);
        let integer_names = choices(stock, integer_rule.parse_symbol);
        assert!(boolean_names.is_disjoint(&integer_names));
        assert_eq!(
            all_names,
            boolean_names.union(&integer_names).copied().collect()
        );
        assert!(boolean_names.contains("spawn_mobs") && boolean_names.contains("spawn_monsters"));
        assert!(integer_names.contains("random_tick_speed"));
        assert_eq!(
            choices(stock, boolean_value.parse_symbol),
            BTreeSet::from(["true", "false"])
        );
        assert_eq!(
            integer_value.parse_symbol,
            arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_INT
        );
        assert_coordinate_suggestions(stock, execute)?;
        assert_named_color_suggestions(stock)?;
        assert_time_suggestions(stock)?;
        assert_give_item_suggestions(stock)?;
        assert_registry_suggestions(stock)?;
        assert_sound_and_slot_choices(stock)?;
        assert_place_choices(stock)?;
        assert_dynamic_choices(stock)?;
        assert_advancement_criteria(stock, true)?;
        assert_ticking_area_names(stock, true)?;
        assert_tag_suggestions(stock, true)?;
        assert_score_holder_targets(stock)?;
        Ok(())
    }

    #[test]
    fn root_hides_a_manual_alias_to_a_restricted_target() -> io::Result<()> {
        let mut dispatcher = CommandDispatcher::new();
        for (name, alias, allowed) in [
            ("restricted", "restricted_alias", false),
            ("open", "open_alias", true),
        ] {
            let target = dispatcher.register(
                command::<CommandSource>(name, "test permission")
                    .requires(move |_: &CommandSource| allowed),
            );
            dispatcher.register(
                command::<CommandSource>(alias, "test alias")
                    .redirect(Redirection::Local(target.into())),
            );
            let node = dispatcher
                .tree
                .get(alias)
                .map(NodeId::from)
                .ok_or_else(|| io::Error::other("missing test alias"))?;
            assert_eq!(
                visible_root(&dispatcher.tree[node], &dispatcher, &CommandSource::dummy()),
                allowed
            );
        }
        Ok(())
    }

    #[test]
    fn rich_arguments_keep_all_item_choices_at_the_overload_limit() -> io::Result<()> {
        let source = CommandSource::dummy();
        let mut enum_values = IndexSet::default();
        let mut enums = Vec::new();
        let mut soft_enums = dynamic::scoreboard_choices(&source);
        let mut ctx = BuilderContext {
            enum_values: &mut enum_values,
            enums: &mut enums,
            soft_enums: &mut soft_enums,
            text_registry_symbols: FxHashSet::default(),
            source: &source,
            signature_id: ROOT_NODE_ID,
            chain_index: 0,
            has_chain: false,
        };
        let mut params = Vec::new();
        append_bedrock_argument(
            &mut params,
            "item",
            &ArgumentType::ItemStack,
            None,
            &mut ctx,
        );
        append_bedrock_argument(
            &mut params,
            "time",
            &ArgumentType::Time { min: 0 },
            None,
            &mut ctx,
        );
        let mut overloads: Vec<_> = (0..BEDROCK_MAX_OVERLOADS)
            .map(|_| OverloadData {
                is_chaining: false,
                parameter_data: params.clone(),
            })
            .collect();
        add_parameter_overloads(&mut overloads, &mut ctx);

        let (_, items) = registry::choices(&ArgumentType::ItemStack)
            .ok_or_else(|| io::Error::other("missing item registry"))?;
        assert_eq!(overloads.len(), BEDROCK_MAX_OVERLOADS);
        assert_eq!(soft_enums.len(), 3);
        assert_eq!(soft_enums[2].enum_options, items);
        assert!(overloads.iter().all(|overload| {
            overload.parameter_data[0].parse_symbol
                == arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | 2
                && overload.parameter_data[1].parse_symbol == TEXT_PARAMETER
        }));
        Ok(())
    }

    fn assert_legacy_catalog(
        dispatcher: &CommandDispatcher,
        source: &CommandSource,
        client: &BedrockClient,
    ) -> io::Result<()> {
        let previous_protocol = client
            .protocol_version
            .swap(1, std::sync::atomic::Ordering::Relaxed);
        let legacy = build_bedrock_catalog(dispatcher, source);
        client
            .protocol_version
            .store(previous_protocol, std::sync::atomic::Ordering::Relaxed);
        assert_registry_suggestions(&legacy)?;
        assert_tag_suggestions(&legacy, false)?;
        assert_advancement_criteria(&legacy, false)?;
        assert_ticking_area_names(&legacy, false)?;
        assert_named_color_suggestions(&legacy)?;
        assert!(
            !legacy
                .soft_enums
                .iter()
                .any(|data| data.enum_name == dynamic::Catalog::ScoreHolders.name())
        );
        Ok(())
    }

    #[tokio::test]
    async fn operator_catalog_preserves_stock_arguments_and_bounds_individual_overloads()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        player.permission_lvl.store(PermissionLvl::Zero);
        let member = CommandSender::Player(player.clone()).into_source(&server);
        let member_catalog = build_bedrock_catalog(&server.command_dispatcher.load(), &member);
        assert_eq!(
            member_catalog
                .soft_enums
                .iter()
                .map(|data| data.enum_name.as_str())
                .collect::<Vec<_>>(),
            ["ScoreboardObjectives", "SculithTeams"]
        );
        assert!(member_catalog.commands.iter().all(|command| {
            !matches!(
                command.name.as_str(),
                "give" | "tag" | "advancement" | "tickingarea" | "team" | "waypoint"
            )
        }));
        assert!(
            member_catalog
                .enum_data
                .iter()
                .all(|data| !matches!(data.name.as_str(), "Item" | "SculithNamedColors"))
        );
        player.permission_lvl.store(PermissionLvl::Four);
        let source = CommandSender::Player(player).into_source(&server);
        assert_stock_catalog(&build_bedrock_catalog(
            &server.command_dispatcher.load(),
            &source,
        ))?;
        assert_legacy_catalog(&server.command_dispatcher.load(), &source, &client)?;

        let mut dispatcher = CommandDispatcher::new();
        for (name, branches) in [
            ("within_limit", BEDROCK_MAX_OVERLOADS),
            ("over_limit", BEDROCK_MAX_OVERLOADS + 1),
        ] {
            let mut root = command::<CommandSource>(name, "test overload limits");
            for index in 0..branches {
                root = root.then(
                    literal(format!("{name}_{index}"))
                        .executes(|_: &CommandContext<'_, CommandSource>| Ok(1)),
                );
            }
            dispatcher.register(root);
        }
        let toggle = NodeId::from(
            dispatcher.register(
                command::<CommandSource>("toggle", "test boolean values").then(
                    argument("enabled", BoolArgumentType)
                        .executes(|_: &CommandContext<'_, CommandSource>| Ok(1)),
                ),
            ),
        );
        for child in dispatcher.tree.get_children(toggle) {
            dispatcher.tree[child].set_redirect(Some(Redirection::Local(toggle)));
        }
        let custom = build_bedrock_catalog(&dispatcher, &source);
        let valid = advertised(&custom, "within_limit")?;
        assert_eq!(valid.overloads.len(), BEDROCK_MAX_OVERLOADS);
        let toggle = advertised(&custom, "toggle")?;
        assert!(toggle.command_data_chained_subcommand_indexes.is_empty());
        assert!(!toggle.overloads[0].is_chaining);
        assert_eq!(
            choices(&custom, toggle.overloads[0].parameter_data[0].parse_symbol),
            BTreeSet::from(["true", "false"])
        );
        let overflow = advertised(&custom, "over_limit")?;
        let [overload] = overflow.overloads.as_slice() else {
            return Err(io::Error::other("expected equivalent overloads to merge").into());
        };
        let [argument] = overload.parameter_data.as_slice() else {
            return Err(io::Error::other("expected one finite argument").into());
        };
        assert_eq!(
            choices(&custom, argument.parse_symbol),
            (0..=BEDROCK_MAX_OVERLOADS)
                .map(|index| format!("over_limit_{index}"))
                .collect::<Vec<_>>()
                .iter()
                .map(String::as_str)
                .collect(),
        );
        assert!(!argument.is_optional);

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
