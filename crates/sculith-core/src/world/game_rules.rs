use std::sync::{Arc, PoisonError};

use sculith_config::PVPConfig;
use sculith_data::{
    bedrock_game_rules::BEDROCK_RULES,
    game_rules::{GameRule, GameRuleRegistry, GameRuleValue},
};
use sculith_protocol::bedrock::client::{
    CGamerulesChanged, GameRule as BedrockGameRule, RuleValue,
};

use crate::{net::bedrock::BedrockClient, server::Server};

use super::World;

fn bedrock_rule(rule: &GameRule) -> Option<&'static (GameRule, &'static str)> {
    BEDROCK_RULES.iter().find(|(known, _)| known == rule)
}

pub fn bedrock_rule_name(rule: &GameRule) -> Option<&'static str> {
    bedrock_rule(rule).map(|(_, name)| *name)
}

fn pack_bedrock_rules(
    registry: &GameRuleRegistry,
    rules: &[(GameRule, &str)],
    config: &PVPConfig,
    clock_paused: bool,
) -> Vec<BedrockGameRule> {
    rules
        .iter()
        .map(|(rule, name)| {
            let editable = *rule != GameRule::Pvp || config.enabled;
            let suppress_daylight = *rule == GameRule::AdvanceTime && clock_paused;
            BedrockGameRule {
                rule_name: (*name).to_owned(),
                rule_can_be_modified: editable,
                rule_value: match registry.get(rule) {
                    GameRuleValue::Bool(value) => {
                        RuleValue::Boolean(*value && editable && !suppress_daylight)
                    }
                    GameRuleValue::Int(value) => {
                        RuleValue::Integer((*value).clamp(0, i64::from(u32::MAX)) as u32)
                    }
                },
            }
        })
        .collect()
}

impl World {
    pub fn get_game_rule(&self, rule: &GameRule) -> GameRuleValue<i64, bool> {
        let level_info = self.level_info.load();
        match level_info.game_rules.get(rule) {
            GameRuleValue::Int(value) => GameRuleValue::Int(*value),
            GameRuleValue::Bool(value) => GameRuleValue::Bool(*value),
        }
    }

    pub fn set_game_rule(&self, rule: &GameRule, value: GameRuleValue<i64, bool>) {
        let previous = self.level_info.rcu(|current| {
            let mut updated = (**current).clone();
            match (updated.game_rules.get_mut(rule), &value) {
                (GameRuleValue::Int(target), GameRuleValue::Int(value)) if *target != *value => {
                    *target = *value;
                }
                (GameRuleValue::Bool(target), GameRuleValue::Bool(value)) if *target != *value => {
                    *target = *value;
                }
                _ => return Arc::clone(current),
            }
            Arc::new(updated)
        });

        let changed = match (previous.game_rules.get(rule), &value) {
            (GameRuleValue::Int(previous), GameRuleValue::Int(value)) => previous != value,
            (GameRuleValue::Bool(previous), GameRuleValue::Bool(value)) => previous != value,
            _ => false,
        };
        if changed
            && let Some(bedrock_rule) = bedrock_rule(rule)
            && let Some(server) = self.server.upgrade()
            && (*rule != GameRule::Pvp || server.advanced_config.pvp.enabled)
        {
            self.for_shared_level_worlds(Some(&server), |world| {
                world.publish_bedrock_rule_change(&server.advanced_config.pvp, bedrock_rule);
            });
        }

        match (rule, value) {
            (GameRule::AdvanceTime, GameRuleValue::Bool(_)) => {
                self.for_shared_level_worlds(self.server.upgrade().as_deref(), |world| {
                    let time = world
                        .level_time
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    time.send_time(world);
                });
            }
            (GameRule::SpectatorsGenerateChunks, GameRuleValue::Bool(_)) => {
                self.for_shared_level_worlds(self.server.upgrade().as_deref(), |world| {
                    for player in world
                        .players
                        .load()
                        .iter()
                        .filter(|player| player.is_spectator())
                    {
                        player.update_chunk_tickets_for_gamemode();
                    }
                });
            }
            _ => {}
        }
    }

    pub(crate) fn pvp_enabled(&self, config: &PVPConfig) -> bool {
        config.enabled && self.level_info.load().game_rules.pvp
    }

    pub(super) fn bedrock_game_rules(
        &self,
        registry: &GameRuleRegistry,
        config: &PVPConfig,
    ) -> Vec<BedrockGameRule> {
        pack_bedrock_rules(registry, BEDROCK_RULES, config, self.clock_is_paused())
    }

    fn clock_is_paused(&self) -> bool {
        self.level_time
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .paused
    }

    pub(super) fn publish_bedrock_daylight_cycle(&self) {
        if let (Some(server), Some(rule)) =
            (self.server.upgrade(), bedrock_rule(&GameRule::AdvanceTime))
        {
            self.publish_bedrock_rule_change(&server.advanced_config.pvp, rule);
        }
    }

    fn publish_bedrock_rule_change(&self, config: &PVPConfig, rule: &(GameRule, &str)) {
        self.publish_bedrock_rules(config, std::slice::from_ref(rule), |packet| {
            self.broadcast_bedrock_spawned(packet);
        });
    }

    pub(crate) fn sync_bedrock_game_rules(&self, client: &BedrockClient) {
        if let Some(server) = self.server.upgrade() {
            self.publish_bedrock_rules(&server.advanced_config.pvp, BEDROCK_RULES, |packet| {
                client.try_enqueue_client_packet(packet);
            });
        }
    }

    fn publish_bedrock_rules(
        &self,
        config: &PVPConfig,
        rules: &[(GameRule, &str)],
        mut send: impl FnMut(&CGamerulesChanged),
    ) {
        let includes_daylight = rules.iter().any(|(rule, _)| *rule == GameRule::AdvanceTime);
        let clock_paused = || includes_daylight && self.clock_is_paused();
        loop {
            let snapshot = self.level_info.load();
            let paused = clock_paused();
            send(&CGamerulesChanged {
                rule_data: pack_bedrock_rules(&snapshot.game_rules, rules, config, paused),
            });
            // Repair an outdated send if a concurrent change queued its update first.
            if snapshot.game_rules == self.level_info.load().game_rules && paused == clock_paused()
            {
                break;
            }
        }
    }

    fn for_shared_level_worlds(&self, server: Option<&Server>, mut apply: impl FnMut(&Self)) {
        apply(self);
        if let Some(server) = server {
            for world in server.worlds.load().iter() {
                if !std::ptr::eq(self, world.as_ref())
                    && Arc::ptr_eq(&self.level_info, &world.level_info)
                {
                    apply(world);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use sculith_data::dimension::Dimension;

    use super::*;
    use crate::net::bedrock::play_input_session;

    fn advertised_daylight_cycle(rules: &[BedrockGameRule]) -> Option<bool> {
        rules.iter().find_map(|rule| {
            if rule.rule_name == "doDayLightCycle"
                && let RuleValue::Boolean(enabled) = &rule.rule_value
            {
                Some(*enabled)
            } else {
                None
            }
        })
    }

    #[test]
    fn shared_rules_use_bedrock_names_and_respect_the_server_pvp_override() {
        let registry = GameRuleRegistry {
            keep_inventory: true,
            pvp: true,
            random_tick_speed: 7,
            ..GameRuleRegistry::default()
        };
        let config = PVPConfig {
            enabled: false,
            ..PVPConfig::default()
        };
        let rows = pack_bedrock_rules(&registry, BEDROCK_RULES, &config, false);
        assert!(rows.iter().any(|r| r.rule_name == "keepInventory"
            && r.rule_can_be_modified
            && matches!(r.rule_value, RuleValue::Boolean(true))));
        assert!(rows.iter().any(|r| r.rule_name == "randomTickSpeed"
            && r.rule_can_be_modified
            && matches!(r.rule_value, RuleValue::Integer(7))));
        assert!(rows.iter().any(|r| r.rule_name == "pvp"
            && !r.rule_can_be_modified
            && matches!(r.rule_value, RuleValue::Boolean(false))));
        assert_eq!(
            bedrock_rule_name(&GameRule::AdvanceTime),
            Some("doDayLightCycle")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bedrock_daylight_projection_follows_each_world_clock()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, primary, _, client) = play_input_session(&directory).await;
        let overworld = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
        let nether = server.try_create_world("arena".into(), Dimension::THE_NETHER)?;
        assert!(Arc::ptr_eq(&overworld.level_info, &nether.level_info));
        assert!(!Arc::ptr_eq(&primary.level_info, &overworld.level_info));

        let config = &server.advanced_config.pvp;
        let rule = bedrock_rule(&GameRule::AdvanceTime).ok_or("Bedrock daylight rule missing")?;
        let assert_state = |world: &World, expected| {
            let initial = world.bedrock_game_rules(&world.level_info.load().game_rules, config);
            assert_eq!(advertised_daylight_cycle(&initial), Some(expected));
            for rules in [BEDROCK_RULES, std::slice::from_ref(rule)] {
                let mut published = None;
                world.publish_bedrock_rules(config, rules, |packet| {
                    published = advertised_daylight_cycle(&packet.rule_data);
                });
                assert_eq!(published, Some(expected));
            }
        };

        primary.set_game_rule(&GameRule::AdvanceTime, GameRuleValue::Bool(true));
        overworld.set_game_rule(&GameRule::AdvanceTime, GameRuleValue::Bool(true));
        assert_state(&overworld, true);
        assert_state(&nether, true);

        overworld.set_clock_paused(true);
        assert!(matches!(
            overworld.get_game_rule(&GameRule::AdvanceTime),
            GameRuleValue::Bool(true)
        ));
        assert_state(&overworld, false);
        assert_state(&nether, true);

        nether.set_game_rule(&GameRule::AdvanceTime, GameRuleValue::Bool(false));
        assert_state(&overworld, false);
        assert_state(&nether, false);
        assert_state(&primary, true);

        nether.set_game_rule(&GameRule::AdvanceTime, GameRuleValue::Bool(true));
        assert_state(&overworld, false);
        assert_state(&nether, true);
        nether.set_clock_paused(true);
        overworld.set_clock_paused(false);
        assert_state(&overworld, true);
        assert_state(&nether, false);

        let mut publications = Vec::new();
        overworld.publish_bedrock_rules(config, std::slice::from_ref(rule), |packet| {
            publications.push(advertised_daylight_cycle(&packet.rule_data));
            if publications.len() == 1 {
                overworld
                    .level_time
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .set_paused(true);
            }
        });
        assert_eq!(publications, [Some(true), Some(false)]);

        primary.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }
}
