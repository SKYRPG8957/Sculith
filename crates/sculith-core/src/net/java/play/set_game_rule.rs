#[allow(clippy::wildcard_imports)]
use super::*;
use sculith_data::game_rules::{GameRule, GameRuleValue};
use sculith_protocol::java::server::play::SSetGameRule;

impl JavaClient {
    pub fn handle_set_game_rule(&self, player: &Player, packet: &SSetGameRule<'_>) {
        if player.permission_lvl.load() < PermissionLvl::Two {
            warn!(
                "Player {} tried to set game rules without required permissions",
                player.gameprofile.name
            );
            return;
        }

        let world = player.world();
        let minecart_improvements_enabled = world.server.upgrade().map_or_else(
            || {
                world
                    .level_info
                    .load()
                    .data_packs
                    .enabled
                    .iter()
                    .any(|p| p == "minecart_improvements" || p == "file/minecart_improvements")
            },
            |s| s.is_feature_enabled("minecraft:minecart_improvements"),
        );

        for entry in &packet.entries {
            let key = entry
                .game_rule_key
                .strip_prefix("minecraft:")
                .unwrap_or(entry.game_rule_key);
            let Some(rule) = GameRule::all().iter().find(|r| r.to_string() == key) else {
                warn!("Unknown game rule: {}", entry.game_rule_key);
                continue;
            };

            if *rule == GameRule::MaxMinecartSpeed && !minecart_improvements_enabled {
                warn!(
                    "Player {} tried to set game rule {} which is not enabled by feature flags",
                    player.gameprofile.name, entry.game_rule_key
                );
                continue;
            }

            let level_info = player.world().level_info.load_full();
            let current_val = level_info.game_rules.get(rule);
            match current_val {
                GameRuleValue::Int(_) => {
                    // Match /gamerule's integer parser and per-rule limits.
                    let (min, max) = rule.int_bounds().unwrap_or((i32::MIN, i32::MAX));
                    if let Ok(val) = entry.value.parse::<i32>()
                        && (min..=max).contains(&val)
                    {
                        player
                            .world()
                            .set_game_rule(rule, GameRuleValue::Int(i64::from(val)));
                        info!(
                            "Player {} set gamerule {} to {}",
                            player.gameprofile.name, key, val
                        );
                    } else {
                        warn!(
                            "Player {} tried to set invalid int value '{}' for gamerule {}",
                            player.gameprofile.name, entry.value, key
                        );
                    }
                }
                GameRuleValue::Bool(_) => {
                    if let Ok(val) = entry.value.parse::<bool>() {
                        player.world().set_game_rule(rule, GameRuleValue::Bool(val));
                        info!(
                            "Player {} set gamerule {} to {}",
                            player.gameprofile.name, key, val
                        );
                    } else {
                        warn!(
                            "Player {} tried to set invalid bool value '{}' for gamerule {}",
                            player.gameprofile.name, entry.value, key
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::bedrock::mixed_block_session;
    use sculith_protocol::{
        ClientPacket, MultiVersionJavaPacket, RawPacket, java::server::play::GameRuleEntry,
    };
    use sculith_util::version::JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

    #[tokio::test]
    async fn java_rule_packets_reject_invalid_integers_without_clamping_or_dropping_other_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        const SNOW: &str = "minecraft:max_snow_accumulation_height";
        const FIRE: &str = "minecraft:fire_spread_radius_around_player";
        const RADIUS: &str = "minecraft:respawn_radius";
        const MESSAGES: &str = "minecraft:show_death_messages";

        let directory = tempfile::tempdir()?;
        let (server, world, [_, java], bedrock) = mixed_block_session(&directory).await;
        let client = java.client.java().ok_or("missing Java connection")?;
        let values = || {
            let level = world.level_info.load();
            let rules = &level.game_rules;
            (
                rules.max_snow_accumulation_height,
                rules.fire_spread_radius_around_player,
                rules.respawn_radius,
                rules.show_death_messages,
            )
        };

        for version in [V_26_3, V_26_4, V_26_4_1] {
            client.version.store(version);
            let send = |rules: &[(&str, &str)]| -> Result<(), Box<dyn std::error::Error>> {
                let packet = SSetGameRule {
                    entries: rules
                        .iter()
                        .map(|&(game_rule_key, value)| GameRuleEntry {
                            game_rule_key,
                            value,
                        })
                        .collect(),
                };
                let mut payload = Vec::new();
                packet.write_packet_data(&mut payload, &version)?;
                client
                    .handle_play_packet(
                        &java,
                        &server,
                        &RawPacket {
                            id: SSetGameRule::to_id(version),
                            payload: payload.into(),
                        },
                    )
                    .map_err(|err| err.to_string())?;
                Ok(())
            };

            java.permission_lvl.store(PermissionLvl::Two);
            send(&[
                (SNOW, "3"),
                (FIRE, "7"),
                (RADIUS, "11"),
                (MESSAGES, "false"),
            ])?;
            assert_eq!(values(), (3, 7, 11, false));
            send(&[
                (SNOW, "9"),
                (FIRE, "-2"),
                (RADIUS, "-1"),
                (MESSAGES, "true"),
            ])?;
            assert_eq!(values(), (3, 7, 11, true));
            send(&[
                (SNOW, "-1"),
                (FIRE, "9223372036854775807"),
                (RADIUS, "2147483648"),
            ])?;
            assert_eq!(values(), (3, 7, 11, true));

            let bounds = [
                (SNOW, "8"),
                (FIRE, "-1"),
                (RADIUS, "0"),
                (MESSAGES, "false"),
            ];
            java.permission_lvl.store(PermissionLvl::Zero);
            send(&bounds)?;
            assert_eq!(values(), (3, 7, 11, true));
            java.permission_lvl.store(PermissionLvl::Two);
            send(&bounds)?;
            assert_eq!(values(), (8, -1, 0, false));
            assert!(!client.is_closed());
        }
        world.players.store(Arc::default());
        client.close();
        bedrock.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
