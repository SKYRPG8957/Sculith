use crate::argument_types::FromStringReader;
use crate::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::context::command_context::CommandContext;
use crate::errors::command_syntax_error::CommandSyntaxError;
use crate::errors::error_types::{CommandErrorType, DISPATCHER_PARSE_EXCEPTION};
use crate::node::attached::AttachedNode;
use crate::string_reader::StringReader;
use crate::suggestion::suggestions::{Suggestions, SuggestionsBuilder};
use sculith_data::data_component_impl::IDSetContent;
use sculith_data::effect::StatusEffect;
use sculith_data::entity::EntityType;
use sculith_data::registry::REGISTRY_V_26_3;
use sculith_data::translation;
use sculith_protocol::java::client::play::SuggestionProviders;
use sculith_util::host_static::HostStatic;
use sculith_util::identifier::Identifier;
use sculith_util::text::TextComponent;
use std::any::Any;
use std::iter::Iterator;
use std::sync::{PoisonError, RwLock};

pub static ENTITY_TYPE_REGISTRY: &Identifier = &Identifier::vanilla_static("entity_type");
pub static ENCHANTMENT_REGISTRY: &Identifier = &Identifier::vanilla_static("enchantment");
pub static MOB_EFFECT_REGISTRY: &Identifier = &Identifier::vanilla_static("mob_effect");
pub static DAMAGE_TYPE_REGISTRY: &Identifier = &Identifier::vanilla_static("damage_type");

static DAMAGE_TYPES: [sculith_data::damage::DamageType; 51] = [
    sculith_data::damage::DamageType::ARROW,
    sculith_data::damage::DamageType::BAD_RESPAWN_POINT,
    sculith_data::damage::DamageType::CACTUS,
    sculith_data::damage::DamageType::CAMPFIRE,
    sculith_data::damage::DamageType::CRAMMING,
    sculith_data::damage::DamageType::DRAGON_BREATH,
    sculith_data::damage::DamageType::DROWN,
    sculith_data::damage::DamageType::DRY_OUT,
    sculith_data::damage::DamageType::ENDER_PEARL,
    sculith_data::damage::DamageType::EXPLOSION,
    sculith_data::damage::DamageType::FALL,
    sculith_data::damage::DamageType::FALLING_ANVIL,
    sculith_data::damage::DamageType::FALLING_BLOCK,
    sculith_data::damage::DamageType::FALLING_STALACTITE,
    sculith_data::damage::DamageType::FIREBALL,
    sculith_data::damage::DamageType::FIREWORKS,
    sculith_data::damage::DamageType::FLY_INTO_WALL,
    sculith_data::damage::DamageType::FREEZE,
    sculith_data::damage::DamageType::GENERIC,
    sculith_data::damage::DamageType::GENERIC_KILL,
    sculith_data::damage::DamageType::HOT_FLOOR,
    sculith_data::damage::DamageType::IN_FIRE,
    sculith_data::damage::DamageType::IN_WALL,
    sculith_data::damage::DamageType::INDIRECT_MAGIC,
    sculith_data::damage::DamageType::LAVA,
    sculith_data::damage::DamageType::LIGHTNING_BOLT,
    sculith_data::damage::DamageType::MACE_SMASH,
    sculith_data::damage::DamageType::MAGIC,
    sculith_data::damage::DamageType::MOB_ATTACK,
    sculith_data::damage::DamageType::MOB_ATTACK_NO_AGGRO,
    sculith_data::damage::DamageType::MOB_PROJECTILE,
    sculith_data::damage::DamageType::ON_FIRE,
    sculith_data::damage::DamageType::OUT_OF_WORLD,
    sculith_data::damage::DamageType::OUTSIDE_BORDER,
    sculith_data::damage::DamageType::PLAYER_ATTACK,
    sculith_data::damage::DamageType::PLAYER_EXPLOSION,
    sculith_data::damage::DamageType::SONIC_BOOM,
    sculith_data::damage::DamageType::SPEAR,
    sculith_data::damage::DamageType::SPIT,
    sculith_data::damage::DamageType::STALAGMITE,
    sculith_data::damage::DamageType::STARVE,
    sculith_data::damage::DamageType::STING,
    sculith_data::damage::DamageType::SULFUR_CUBE_HOT,
    sculith_data::damage::DamageType::SWEET_BERRY_BUSH,
    sculith_data::damage::DamageType::THORNS,
    sculith_data::damage::DamageType::THROWN,
    sculith_data::damage::DamageType::TRIDENT,
    sculith_data::damage::DamageType::UNATTRIBUTED_FIREBALL,
    sculith_data::damage::DamageType::WIND_CHARGE,
    sculith_data::damage::DamageType::WITHER,
    sculith_data::damage::DamageType::WITHER_SKULL,
];

static ERROR_UNKNOWN_RESOURCE: CommandErrorType<2> = CommandErrorType::new(
    translation::java::ARGUMENT_RESOURCE_NOT_FOUND,
    translation::java::ARGUMENT_RESOURCE_NOT_FOUND,
);

static ERROR_INVALID_RESOURCE_TYPE: CommandErrorType<3> = CommandErrorType::new(
    translation::java::ARGUMENT_RESOURCE_INVALID_TYPE,
    translation::java::ARGUMENT_RESOURCE_INVALID_TYPE,
);

static ERROR_NOT_SUMMONABLE_ENTITY: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ENTITY_NOT_SUMMONABLE,
    translation::java::ENTITY_NOT_SUMMONABLE,
);

// Give the stock resolver its own non-zero-sized static. Cloned arguments keep
// this address, while custom resolvers can still use the same registry key.
static ENTITY_TYPE_LOOKUP: fn(Identifier) -> Option<&'static (dyn Any + Send + Sync)> = |id| {
    if id.namespace() != "minecraft" {
        return None;
    }
    EntityType::from_name(id.path()).map(|value| value as &'static (dyn Any + Send + Sync))
};
pub static ENTITY_TYPE_ARGUMENT: ResourceArgument =
    ResourceArgument(ENTITY_TYPE_REGISTRY, &ENTITY_TYPE_LOOKUP);

pub static ENCHANTMENT_ARGUMENT: ResourceArgument =
    ResourceArgument(ENCHANTMENT_REGISTRY, &|id: Identifier| {
        sculith_data::Enchantment::from_name(id.path())
            .or_else(|| sculith_data::Enchantment::from_name(&id.to_string()))
            .map(|value| value as &'static (dyn Any + Send + Sync))
    });

pub static MOB_EFFECT_ARGUMENT: ResourceArgument =
    ResourceArgument(MOB_EFFECT_REGISTRY, &|id: Identifier| {
        sculith_data::effect::StatusEffect::from_name(id.path())
            .or_else(|| sculith_data::effect::StatusEffect::from_minecraft_name(&id.to_string()))
            .map(|value| value as &'static (dyn Any + Send + Sync))
    });

pub type DynamicDamageTypeResolver =
    Box<dyn Fn(&str) -> Option<&'static sculith_data::damage::DamageType> + Send + Sync>;

pub static DYNAMIC_DAMAGE_TYPE_RESOLVER: HostStatic<RwLock<Option<DynamicDamageTypeResolver>>> =
    HostStatic::new(RwLock::new(None));
pub static DYNAMIC_DAMAGE_TYPE_NAMES: HostStatic<RwLock<Vec<String>>> =
    HostStatic::new(RwLock::new(Vec::new()));

pub fn register_dynamic_damage_types(resolver: DynamicDamageTypeResolver, names: Vec<String>) {
    if let Ok(mut guard) = DYNAMIC_DAMAGE_TYPE_RESOLVER.write() {
        *guard = Some(resolver);
    }
    if let Ok(mut guard) = DYNAMIC_DAMAGE_TYPE_NAMES.write() {
        *guard = names;
    }
}

/// Identifiers accepted by the stock registry and the currently loaded datapacks.
#[must_use]
pub fn damage_type_choices() -> Vec<String> {
    let mut names = DYNAMIC_DAMAGE_TYPE_NAMES
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(registry) = REGISTRY_V_26_3
        .iter()
        .find(|registry| registry.registry_id == "damage_type")
    {
        names.extend(
            registry
                .entries
                .iter()
                .map(|entry| format!("minecraft:{}", entry.name)),
        );
    }
    names.sort_unstable();
    names.dedup();
    names
}

pub static DAMAGE_TYPE_ARGUMENT: ResourceArgument =
    ResourceArgument(DAMAGE_TYPE_REGISTRY, &|id: Identifier| {
        if let Ok(guard) = DYNAMIC_DAMAGE_TYPE_RESOLVER.read()
            && let Some(resolver) = guard.as_ref()
        {
            let id_str = id.to_string();
            let path_str = id.path();
            if let Some(dt) = resolver(&id_str).or_else(|| resolver(path_str)) {
                return Some(dt as &'static (dyn Any + Send + Sync));
            }
        }

        let dt = sculith_data::damage::DamageType::from_name(id.path())
            .or_else(|| sculith_data::damage::DamageType::from_name(&id.to_string()))?;
        let idx = dt.id as usize;
        DAMAGE_TYPES
            .get(idx)
            .map(|val| val as &'static (dyn Any + Send + Sync))
    });

#[derive(Clone)]
pub struct ResourceArgument(
    pub &'static Identifier,
    pub &'static (dyn Fn(Identifier) -> Option<&'static (dyn Any + Send + Sync)> + Send + Sync),
);

impl<S: crate::source::CommandSource> ArgumentType<S> for ResourceArgument {
    type Item = &'static (dyn Any + Send + Sync);

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        ArgumentType::parse_with_source(self, reader, &crate::source::DummySource::default())
    }

    fn parse_with_source(
        &self,
        reader: &mut StringReader,
        source: &S,
    ) -> Result<Self::Item, CommandSyntaxError> {
        let identifier = Identifier::from_reader(reader)?;
        self.1(identifier.clone())
            .or_else(|| {
                if !self.is_stock_entity_type() || identifier.namespace() != "minecraft" {
                    return None;
                }
                let alias = source.registry_alias(
                    sculith_data::tag::RegistryKey::EntityType,
                    identifier.path(),
                )?;
                self.1(Identifier::vanilla(alias).ok()?)
            })
            .ok_or_else(|| {
                ERROR_UNKNOWN_RESOURCE.create(
                    reader,
                    TextComponent::text(identifier.path().to_string()),
                    TextComponent::text(self.0.to_string()),
                )
            })
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext<S>,
        suggestions_builder: SuggestionsBuilder,
    ) -> Suggestions {
        if self.0 == ENTITY_TYPE_REGISTRY {
            let entity_types = EntityType::ALL
                .iter()
                .filter(|entity_type| entity_type.summonable)
                .map(|entity_type| format!("minecraft:{}", entity_type.resource_name));
            suggestions_builder
                .filter_and_suggest_lowercase(entity_types)
                .build()
        } else if self.0 == ENCHANTMENT_REGISTRY {
            let enchantments = sculith_data::Enchantment::ALL
                .iter()
                .map(|enchantment| enchantment.name)
                .collect::<Vec<_>>();
            suggestions_builder
                .filter_and_suggest(&enchantments)
                .build()
        } else if self.0 == MOB_EFFECT_REGISTRY {
            let effects = (0..=u16::from(u8::MAX))
                .filter_map(StatusEffect::from_id)
                .map(|effect| effect.minecraft_name)
                .collect::<Vec<_>>();
            suggestions_builder.filter_and_suggest(&effects).build()
        } else if self.0 == DAMAGE_TYPE_REGISTRY {
            suggestions_builder
                .filter_and_suggest_lowercase(damage_type_choices())
                .build()
        } else {
            Suggestions::empty()
        }
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::Resource {
            identifier: self.0.clone(),
        }
    }

    fn override_suggestion_providers(&self) -> Option<SuggestionProviders> {
        (self.0 == ENTITY_TYPE_REGISTRY).then_some(SuggestionProviders::SummonableEntities)
    }
}

impl ResourceArgument {
    #[must_use]
    pub fn is_stock_entity_type(&self) -> bool {
        self.0 == ENTITY_TYPE_REGISTRY && std::ptr::addr_eq(self.1, &raw const ENTITY_TYPE_LOOKUP)
    }

    pub fn get_resource<T: 'static, S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
        registry_key: &Identifier,
    ) -> Result<&'static T, CommandSyntaxError> {
        let missing_argument = || {
            DISPATCHER_PARSE_EXCEPTION.create_without_context(TextComponent::text(format!(
                "Could not find argument with name '{name}'"
            )))
        };
        let node = context
            .nodes
            .iter()
            .rev()
            .find_map(|parsed| {
                if let AttachedNode::Argument(cur) = &context.tree[parsed.node]
                    && cur.meta.name == name
                {
                    Some(cur)
                } else {
                    None
                }
            })
            .or_else(|| {
                context.tree.iter().find_map(|node| {
                    if let AttachedNode::Argument(cur) = node
                        && cur.meta.name == name
                    {
                        Some(cur)
                    } else {
                        None
                    }
                })
            })
            .ok_or_else(missing_argument)?;
        let result_argument = node
            .meta
            .argument_type
            .as_any()
            .downcast_ref::<Self>()
            .ok_or_else(|| {
                DISPATCHER_PARSE_EXCEPTION.create_without_context(TextComponent::text(format!(
                    "argument with name '{name}' isn't a ResourceArgument"
                )))
            })?;
        let registry_name = result_argument.0;
        let argument = context.arguments.get(name).ok_or_else(missing_argument)?;
        let invalid_resource = || {
            let identifier = argument
                .range
                .substring_slice(context.input.as_str())
                .to_owned();
            ERROR_INVALID_RESOURCE_TYPE.create_without_context(
                TextComponent::text(identifier),
                TextComponent::text(registry_name.to_string()),
                TextComponent::text(registry_key.to_string()),
            )
        };
        if registry_name == registry_key {
            context
                .get_argument::<&'static (dyn Any + Send + Sync)>(name)?
                .downcast_ref::<T>()
                .ok_or_else(invalid_resource)
        } else {
            Err(invalid_resource())
        }
    }

    pub fn get_entity_type<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<&'static EntityType, CommandSyntaxError> {
        Self::get_resource(context, name, ENTITY_TYPE_REGISTRY)
    }

    pub fn get_enchantment<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<&'static sculith_data::Enchantment, CommandSyntaxError> {
        Self::get_resource(context, name, ENCHANTMENT_REGISTRY)
    }

    pub fn get_mob_effect<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<&'static sculith_data::effect::StatusEffect, CommandSyntaxError> {
        Self::get_resource(context, name, MOB_EFFECT_REGISTRY)
    }

    pub fn get_damage_type<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<&'static sculith_data::damage::DamageType, CommandSyntaxError> {
        Self::get_resource(context, name, DAMAGE_TYPE_REGISTRY)
    }

    pub fn get_summonable_entity_type<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<&'static EntityType, CommandSyntaxError> {
        let val: &'static EntityType = Self::get_resource(context, name, ENTITY_TYPE_REGISTRY)?;
        if val.summonable {
            Ok(val)
        } else {
            Err(ERROR_NOT_SUMMONABLE_ENTITY
                .create_without_context(TextComponent::text(val.resource_name)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::DummySource;

    #[test]
    fn stock_entities_do_not_claim_custom_namespaces() {
        let source = DummySource::default();
        for name in ["cow", "minecraft:cow"] {
            let mut reader = StringReader::new(name);
            assert_eq!(
                ENTITY_TYPE_ARGUMENT
                    .parse_with_source(&mut reader, &source)
                    .ok()
                    .and_then(|value| value.downcast_ref::<EntityType>())
                    .map(|entity| entity.resource_name),
                Some("cow")
            );
            assert!(!reader.can_read_char());
        }
        let mut reader = StringReader::new("plugin:cow");
        assert!(
            ENTITY_TYPE_ARGUMENT
                .parse_with_source(&mut reader, &source)
                .is_err()
        );
        let custom = ResourceArgument(ENTITY_TYPE_REGISTRY, &|id| {
            (id.namespace() == "plugin" && id.path() == "cow").then_some(&EntityType::PIG)
        });
        assert_eq!(
            custom
                .parse_with_source(&mut StringReader::new("plugin:cow"), &source)
                .ok()
                .and_then(|value| value.downcast_ref::<EntityType>())
                .map(|entity| entity.resource_name),
            Some("pig")
        );
    }
}
