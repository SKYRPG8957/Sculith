use super::parser::{EntitySelectorParser, Flags};
use super::{EntitySelectorPredicate, entity_actual_name};
use crate::command::{CommandSender, CommandSource};
use crate::entity::EntityBase;
use crate::world::World;
use sculith_data::entity::EntityType;

#[derive(Clone, Copy, Debug)]
pub enum ValueKind {
    Name,
    Team,
    Tag,
    Objective,
}

pub(super) fn for_each_value(
    source: &CommandSource,
    parser: &EntitySelectorParser<'_, '_>,
    kind: ValueKind,
    mut visit: impl FnMut(&str),
) {
    match kind {
        ValueKind::Name | ValueKind::Tag => for_each_entity(source, parser, |entity| {
            visit_entity(entity, kind, &mut visit);
        }),
        ValueKind::Team | ValueKind::Objective if parser.is_current_entity => {
            if let Some(entity) = source.entity.as_deref() {
                visit_scoreboard(&entity.get_entity().world.load(), kind, &mut visit);
            }
        }
        ValueKind::Team | ValueKind::Objective => for_each_world(source, parser, |world| {
            visit_scoreboard(world, kind, &mut visit);
        }),
    }
}

fn for_each_entity(
    source: &CommandSource,
    parser: &EntitySelectorParser<'_, '_>,
    mut visit: impl FnMut(&dyn EntityBase),
) {
    let (origin, bounding_box) = parser.live_suggestion_bounds(source.position);
    let predicates = parser.live_suggestion_predicates();
    let includes_players = parser
        .entity_type
        .is_none_or(|entity_type| entity_type.id == EntityType::PLAYER.id);
    let includes_non_players = parser.includes_entities()
        && parser
            .entity_type
            .is_none_or(|entity_type| entity_type.id != EntityType::PLAYER.id);

    let mut visit_candidate = |entity: &dyn EntityBase| {
        // Avoid evaluating predicates that may acquire locks or inspect user-defined data.
        if predicates.iter().any(|predicate| {
            matches!(
                predicate,
                EntitySelectorPredicate::EntityType(..) | EntitySelectorPredicate::IsAlive
            ) && !predicate.test(entity)
        }) {
            return;
        }

        let base = entity.get_entity();
        if bounding_box
            .as_ref()
            .is_some_and(|area| !base.bounding_box.load().intersects(area))
            || parser.distance.is_some_and(|bounds| {
                !bounds.matches_square(base.pos.load().squared_distance_to_vec(&origin))
            })
        {
            return;
        }
        if base.entity_type.id == EntityType::PLAYER.id
            && let CommandSender::Player(requester) = &source.output
            && !requester.can_see_player(&base.entity_uuid)
        {
            return;
        }
        visit(entity);
    };

    if parser.is_current_entity {
        if let Some(entity) = source.entity.as_deref() {
            let includes_actor = if entity.get_player().is_some() {
                includes_players
            } else {
                includes_non_players
            };
            if includes_actor {
                visit_candidate(entity);
            }
        }
    } else {
        for_each_world(source, parser, |world| {
            if includes_players {
                for player in world.players.load().iter() {
                    visit_candidate(player.as_ref());
                }
            }
            if includes_non_players {
                for entity in world.entities.load().iter() {
                    visit_candidate(entity.as_ref());
                }
            }
        });
    }
}

fn for_each_world(
    source: &CommandSource,
    parser: &EntitySelectorParser<'_, '_>,
    mut visit_world: impl FnMut(&World),
) {
    if parser.has_flag(Flags::WORLD_LIMITED) {
        if let Some(world) = source.world.as_deref() {
            visit_world(world);
        }
    } else if let Some(server) = &source.server {
        for world in server.worlds.load().iter() {
            visit_world(world);
        }
    }
}

fn visit_scoreboard(world: &World, kind: ValueKind, visit: &mut impl FnMut(&str)) {
    let scoreboard = world
        .scoreboard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match kind {
        ValueKind::Team => {
            for team in scoreboard.get_teams().keys() {
                visit(team);
            }
        }
        ValueKind::Objective => {
            for objective in scoreboard.get_objectives().keys() {
                visit(objective);
            }
        }
        ValueKind::Name | ValueKind::Tag => {}
    }
}

fn visit_entity(entity: &dyn EntityBase, kind: ValueKind, visit: &mut impl FnMut(&str)) {
    match kind {
        ValueKind::Name => visit(&entity_actual_name(entity)),
        ValueKind::Tag => {
            let tags = entity
                .get_entity()
                .scoreboard_tags
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for tag in tags.iter() {
                visit(tag);
            }
        }
        ValueKind::Team | ValueKind::Objective => {}
    }
}
