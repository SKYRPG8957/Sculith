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
    node::{
        Redirection,
        attached::{AttachedNode, NodeId},
        dispatcher::CommandDispatcher,
        tree::ROOT_NODE_ID,
    },
};
use crate::entity::player::Player;
use crate::server::Server;
use sculith_protocol::bedrock::client::available_commands::{
    CAvailableCommands, ChainedSubcommandData, ChainedSubcommandRelationship, CommandData,
    EnumData, OverloadData, ParamData, arg_flags, arg_types, param_options,
};
use sculith_protocol::java::client::play::SuggestionProviders;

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
    enum_values: &'a mut Vec<String>,
    enums: &'a mut Vec<EnumData>,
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

pub fn send_bedrock_commands_packet(
    player: &Arc<Player>,
    server: &Arc<Server>,
    dispatcher: &CommandDispatcher,
) {
    let crate::net::ClientPlatform::Bedrock(bedrock_client) = player.client.as_ref() else {
        return;
    };
    let source = super::CommandSender::Player(player.clone()).into_source(server);
    let packet = build_bedrock_catalog(dispatcher, &source);
    if let Ok(data) = bedrock_client.serialize_packet(&packet) {
        bedrock_client.try_enqueue_packet(data);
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
    let mut enum_values: Vec<String> = Vec::new();
    let mut enums: Vec<EnumData> = Vec::new();
    let mut chained_subcommand_values = Vec::new();
    let mut chained_subcommand_data = Vec::new();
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
                if !signature.requirements().evaluate(source)
                    || dispatcher.is_disabled(&signature.name())
                {
                    continue;
                }
            }
        }
        let child_ids: Vec<_> = signature.children_ref().values().copied().collect();
        let enum_value_start = enum_values.len();
        let enum_start = enums.len();
        let chained_value_start = chained_subcommand_values.len();

        let mut ctx = BuilderContext {
            enum_values: &mut enum_values,
            enums: &mut enums,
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
        let chain = (ctx.has_chain
            && overloads.len() <= BEDROCK_MAX_OVERLOADS
            && chained_subcommand_data.len() < BEDROCK_MAX_CHAIN_TABLES
            && name.len() + "_chained".len() <= BEDROCK_MAX_COMMAND_NAME_BYTES)
            .then(|| {
                build_chained_subcommand(
                    &name,
                    &mut overloads,
                    &ctx,
                    &mut chained_subcommand_values,
                )
            });
        let mut command_data_chained_subcommand_indexes = Vec::new();
        if overloads.len() > BEDROCK_MAX_OVERLOADS
            || ctx.has_chain
                && chain.as_ref().is_none_or(|data| {
                    data.subcommand_values.len() > BEDROCK_MAX_CHAIN_RELATIONSHIPS
                })
        {
            ctx.enum_values.truncate(enum_value_start);
            ctx.enums.truncate(enum_start);
            chained_subcommand_values.truncate(chained_value_start);
            overloads = vec![raw_bedrock_overload(node.command().is_some())];
        } else if let Some(chain) = chain {
            command_data_chained_subcommand_indexes.push(ctx.chain_index);
            chained_subcommand_data.push(chain);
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
        enum_values,
        chained_subcommand_values,
        post_fixes: Vec::new(),
        chained_subcommand_data,
        enum_data: enums,
        commands,
        soft_enums: Vec::new(),
        constraints: Vec::new(),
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
    names: &mut Vec<String>,
) -> ChainedSubcommandData {
    let mut relationships: Vec<ChainedSubcommandRelationship> = Vec::new();
    for overload in overloads {
        overload.is_chaining = true;
        let Some(first) = overload.parameter_data.first() else {
            continue;
        };
        let Some(enum_index) = bedrock_literal_enum_index(first, ctx) else {
            continue;
        };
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
    if is_root_executable {
        overloads.push(OverloadData {
            is_chaining: false,
            parameter_data: Vec::new(),
        });
    }
    collect_overloads_from_attached(tree, child_ids, &[], &mut overloads, ctx);
    if overloads.is_empty() {
        overloads.push(OverloadData {
            is_chaining: false,
            parameter_data: Vec::new(),
        });
    }
    overloads
}

fn collect_overloads_from_attached(
    tree: &[&AttachedNode],
    child_ids: &[NodeId],
    current_params: &[ParamData],
    overloads: &mut Vec<OverloadData>,
    ctx: &mut BuilderContext,
) {
    for &child_id in child_ids {
        if overloads.len() > BEDROCK_MAX_OVERLOADS {
            return;
        }
        let idx = child_id.0.get() - 1;
        let Some(node) = tree.get(idx) else { continue };
        if !node.requirements().evaluate(ctx.source) {
            continue;
        }

        let param = match node {
            AttachedNode::Literal(lit) => bedrock_literal_parameter(&lit.meta.literal, ctx),
            AttachedNode::Command(cmd) => bedrock_literal_parameter(&cmd.meta.literal, ctx),
            AttachedNode::Argument(arg) => ParamData {
                name: arg.meta.name.to_string(),
                parse_symbol: bedrock_param_type(&arg.meta.argument_type.client_side_parser(), ctx),
                is_optional: false,
                options: 0,
            },
            AttachedNode::Root(_) => continue,
        };
        let mut params = current_params.to_vec();
        params.push(param);
        let executable = node.command().is_some();
        let redirect = node.redirect();
        let chains = redirect == Some(Redirection::Local(ctx.signature_id))
            && bedrock_literal_enum_index(&params[0], ctx).is_some();
        if executable && !chains {
            overloads.push(OverloadData {
                is_chaining: false,
                parameter_data: params.clone(),
            });
        }

        match redirect {
            Some(Redirection::Root) => {
                params.push(ParamData {
                    name: "command".into(),
                    parse_symbol: arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_COMMAND,
                    is_optional: false,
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
                collect_overloads_from_attached(tree, &children, &params, overloads, ctx);
            }
        }
    }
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

fn ensure_enum_value(enum_values: &mut Vec<String>, value: &str) -> u32 {
    let index = enum_values
        .iter()
        .position(|v| v == value)
        .unwrap_or_else(|| {
            enum_values.push(value.to_string());
            enum_values.len() - 1
        });
    index as u32
}

fn ensure_command_enum(
    enums: &mut Vec<EnumData>,
    enum_values: &mut Vec<String>,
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
        ArgumentType::Integer { .. } | ArgumentType::Long { .. } | ArgumentType::Time { .. } => {
            arg_types::ARG_TYPE_INT
        }
        ArgumentType::Float { .. } | ArgumentType::Double { .. } => arg_types::ARG_TYPE_FLOAT,
        ArgumentType::Bool => return bedrock_boolean_symbol(ctx),
        ArgumentType::Entity { .. }
        | ArgumentType::GameProfile
        | ArgumentType::ScoreHolder { .. } => arg_types::ARG_TYPE_TARGET,
        ArgumentType::BlockPos | ArgumentType::ColumnPos => arg_types::ARG_TYPE_BLOCK_POS,
        ArgumentType::Vec3 | ArgumentType::Vec2 | ArgumentType::Rotation | ArgumentType::Angle => {
            arg_types::ARG_TYPE_ENTITY_POS
        }
        ArgumentType::String(StringProtoArgBehavior::GreedyPhrase) => arg_types::ARG_TYPE_RAW_TEXT,
        ArgumentType::Message => arg_types::ARG_TYPE_MESSAGE,
        ArgumentType::IntRange | ArgumentType::FloatRange => arg_types::ARG_TYPE_INT_RANGE,
        ArgumentType::ItemSlot | ArgumentType::ItemSlots => arg_types::ARG_TYPE_EQUIPMENT_SLOT,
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
        argument_types::core::bool::BoolArgumentType,
        context::command_context::CommandContext,
    };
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
        for name in ["as", "run"] {
            assert!(subcommands.iter().any(|relationship| {
                stock.chained_subcommand_values[relationship.index.0 as usize] == name
            }));
        }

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
        assert!(advertised(stock, "give")?.overloads.iter().any(|overload| {
            overload.parameter_data.first().is_some_and(|param| {
                param.parse_symbol == arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_TARGET
            })
        }));
        Ok(())
    }

    #[tokio::test]
    async fn operator_catalog_preserves_stock_arguments_and_bounds_individual_overloads()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        player.permission_lvl.store(PermissionLvl::Four);
        let source = CommandSender::Player(player).into_source(&server);
        assert_stock_catalog(&build_bedrock_catalog(
            &server.command_dispatcher.load(),
            &source,
        ))?;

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
        assert_eq!(custom.enum_values.len(), BEDROCK_MAX_OVERLOADS + 2);
        let toggle = advertised(&custom, "toggle")?;
        assert!(toggle.command_data_chained_subcommand_indexes.is_empty());
        assert!(!toggle.overloads[0].is_chaining);
        assert_eq!(
            choices(&custom, toggle.overloads[0].parameter_data[0].parse_symbol),
            BTreeSet::from(["true", "false"])
        );
        let overflow = advertised(&custom, "over_limit")?;
        let [overload] = overflow.overloads.as_slice() else {
            return Err(io::Error::other("expected one bounded overload").into());
        };
        let [argument] = overload.parameter_data.as_slice() else {
            return Err(io::Error::other("expected one raw argument").into());
        };
        assert_eq!(
            argument.parse_symbol,
            arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_RAW_TEXT
        );
        assert!(!argument.is_optional);

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
