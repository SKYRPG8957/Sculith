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

pub fn send_bedrock_commands_packet(
    player: &Arc<Player>,
    server: &Arc<Server>,
    dispatcher: &CommandDispatcher,
) {
    let mut enum_values: Vec<String> = Vec::new();
    let mut enums: Vec<EnumData> = Vec::new();
    let mut chained_subcommand_values = Vec::new();
    let mut chained_subcommand_data = Vec::new();
    let mut commands: Vec<CommandData> = Vec::new();
    let source = &super::CommandSender::Player(player.clone()).into_source(server);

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
        let mut command_data_chained_subcommand_indexes = Vec::new();
        if ctx.has_chain {
            command_data_chained_subcommand_indexes.push(ctx.chain_index);
            chained_subcommand_data.push(build_chained_subcommand(
                &name,
                &mut overloads,
                &ctx,
                &mut chained_subcommand_values,
            ));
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

    let packet = CAvailableCommands {
        enum_values,
        chained_subcommand_values,
        post_fixes: Vec::new(),
        chained_subcommand_data,
        enum_data: enums,
        commands,
        soft_enums: Vec::new(),
        constraints: Vec::new(),
    };

    if let crate::net::ClientPlatform::Bedrock(bedrock_client) = player.client.as_ref()
        && let Ok(data) = bedrock_client.serialize_packet(&packet)
    {
        bedrock_client.try_enqueue_packet(data);
    }
}

fn build_gamerule_overloads(
    tree: &[&AttachedNode],
    child_ids: &[NodeId],
    ctx: &mut BuilderContext,
) -> Option<Vec<OverloadData>> {
    const VALUE_SYMBOL: u32 = arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_INT;
    let mut names = Vec::with_capacity(child_ids.len());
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
            || bedrock_param_type(&argument.meta.argument_type.client_side_parser()) != VALUE_SYMBOL
            || value.redirect().is_some()
            || value.command().is_none()
            || !value.children_ref().is_empty()
            || !value.requirements().evaluate(ctx.source)
        {
            return None;
        }
        names.push(rule.meta.literal.to_string());
    }
    if names.is_empty() {
        return None;
    }

    // All permitted rules have the same two Bedrock signatures. A shared enum
    // advertises every name without a separate pair of overloads per rule.
    let index = ensure_command_enum(ctx.enums, ctx.enum_values, "GameRule", &names) as u32;
    let rule = ParamData {
        name: "rule".into(),
        parse_symbol: arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM | index,
        is_optional: false,
        options: 0,
    };
    Some(vec![
        OverloadData {
            is_chaining: false,
            parameter_data: vec![rule.clone()],
        },
        OverloadData {
            is_chaining: false,
            parameter_data: vec![
                rule,
                ParamData {
                    name: "value".into(),
                    parse_symbol: VALUE_SYMBOL,
                    is_optional: false,
                    options: 0,
                },
            ],
        },
    ])
}

fn build_chained_subcommand(
    name: &str,
    overloads: &mut [OverloadData],
    ctx: &BuilderContext,
    names: &mut Vec<String>,
) -> ChainedSubcommandData {
    let mut relationships: Vec<ChainedSubcommandRelationship> = Vec::new();
    let enum_flags = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM;
    for overload in overloads {
        overload.is_chaining = true;
        let Some(first) = overload.parameter_data.first() else {
            continue;
        };
        if first.parse_symbol & enum_flags != enum_flags {
            continue;
        }
        // Literal parameters map to one fixed enum value. The chain table links
        // each subcommand name to that parameter's enum index.
        let enum_index = first.parse_symbol & !enum_flags;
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
                parse_symbol: bedrock_param_type(&arg.meta.argument_type.client_side_parser()),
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
            && params[0].parse_symbol & arg_flags::ARG_FLAG_ENUM != 0;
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
    let enum_idx = ensure_command_enum(
        ctx.enums,
        ctx.enum_values,
        &format!("SubCommand_{name}"),
        &[name.to_string()],
    );
    ParamData {
        name: name.to_string(),
        parse_symbol: arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM | enum_idx as u32,
        is_optional: false,
        options: 0,
    }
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
    values: &[String],
) -> usize {
    if let Some(pos) = enums.iter().position(|e| e.name == name) {
        return pos;
    }

    enums.push(EnumData {
        name: name.to_string(),
        values: values
            .iter()
            .map(|val| ensure_enum_value(enum_values, val))
            .collect(),
    });

    enums.len() - 1
}

const fn bedrock_param_type(arg: &ArgumentType) -> u32 {
    let base = match arg {
        ArgumentType::Integer { .. } | ArgumentType::Long { .. } | ArgumentType::Time { .. } => {
            arg_types::ARG_TYPE_INT
        }
        ArgumentType::Float { .. } | ArgumentType::Double { .. } => arg_types::ARG_TYPE_FLOAT,
        ArgumentType::Bool => arg_types::ARG_TYPE_INT,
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
