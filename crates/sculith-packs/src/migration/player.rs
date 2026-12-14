use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::Value;

use crate::{MAX_JSON_BYTES, bedrock_json, confined};

use super::{AnimationReport, controller::Controllers};

const MAX_CLIPS: usize = 64;
const MAX_KEYS: usize = 4096;
const MAX_LENGTH: f32 = 600.0;

/// Companion reads only this numeric format. Bedrock expressions are never run on Java.
#[derive(Serialize)]
struct Clip<'a> {
    id: &'a str,
    condition: &'static str,
    playback: &'static str,
    length: f32,
    replace: bool,
    channels: Vec<Channel>,
}

#[derive(Serialize)]
struct Channel {
    bone: &'static str,
    property: &'static str,
    keys: Vec<[f32; 4]>,
}

pub(super) fn condition(value: &str) -> Option<&'static str> {
    if value.len() > 128 {
        return None;
    }
    let compact: String = value
        .trim()
        .trim_end_matches(';')
        .split_ascii_whitespace()
        .collect();
    let key = compact.as_str();
    Some(
        match key
            .strip_prefix("query.")
            .or_else(|| key.strip_prefix("q."))
            .unwrap_or(key)
        {
            "1" | "1.0" | "true" => "always",
            "is_moving"
            | "ground_speed>0"
            | "ground_speed>0.0"
            | "modified_move_speed>0"
            | "modified_move_speed>0.0" => "moving",
            "ground_speed==0"
            | "ground_speed==0.0"
            | "modified_move_speed==0"
            | "modified_move_speed==0.0"
            | "!query.is_moving"
            | "!q.is_moving" => "idle",
            "is_sprinting" => "sprinting",
            "is_sneaking" => "crouching",
            "is_swimming" => "swimming",
            "is_gliding" => "gliding",
            "is_sleeping" => "sleeping",
            "is_using_item" => "using",
            "is_on_ground" => "grounded",
            "!query.is_on_ground" | "!q.is_on_ground" => "airborne",
            "is_riding" => "riding",
            _ => return None,
        },
    )
}

fn inferred_condition(id: &str) -> Option<&'static str> {
    Some(match id.strip_prefix("animation.player.")? {
        "idle" | "standing" => "idle",
        "walk" | "walking" | "move" => "moving",
        "run" | "running" | "sprint" => "sprinting",
        "sneak" | "crouch" | "crouching" => "crouching",
        "swim" | "swimming" => "swimming",
        "glide" | "elytra" => "gliding",
        "sleep" | "sleeping" => "sleeping",
        "attack" => "attacking",
        "ride" | "riding" => "riding",
        _ => return None,
    })
}

pub(super) fn action(value: &Value) -> Option<(&str, Option<&'static str>)> {
    if let Some(alias) = value.as_str() {
        return Some((alias, Some("always")));
    }
    let (alias, query) = value
        .as_object()
        .filter(|map| map.len() == 1)?
        .iter()
        .next()?;
    Some((alias, query.as_str().and_then(condition)))
}

struct Binding {
    order: usize,
    trigger: &'static str,
}

#[derive(Default)]
struct Bindings {
    clips: BTreeMap<String, Vec<Binding>>,
    count: usize,
}

impl Bindings {
    fn add(&mut self, id: &str, trigger: &'static str) -> Result<()> {
        ensure!(self.count < 512, "too many player animation bindings");
        self.clips.entry(id.to_owned()).or_default().push(Binding {
            order: self.count,
            trigger,
        });
        self.count += 1;
        Ok(())
    }
}

fn bindings(root: &Path, report: &mut AnimationReport) -> Result<Option<Bindings>> {
    let path = "entity/player.entity.json";
    if root.join(path).try_exists()? {
        let entity: Value = bedrock_json::read(&confined(root, path)?)?;
        let description = &entity["minecraft:client_entity"]["description"];
        if description["identifier"] == "minecraft:player" {
            return player_bindings(root, path, description, report);
        }
    }

    // The identifier, not the file name, declares a player. Only fall back
    // to scanning entity files when there is no conventional player file.
    let mut found = None;
    let mut bytes = 0u64;
    for file in files(root, "entity")? {
        bytes = bytes.saturating_add(file.metadata()?.len());
        if bytes > 32 * MAX_JSON_BYTES {
            report.skip("entity", "player definition scan exceeds 32 MiB");
            return Ok(Some(Bindings::default()));
        }
        let Ok(mut entity) = bedrock_json::read::<Value>(&file) else {
            continue;
        };
        let description = &entity["minecraft:client_entity"]["description"];
        if description["identifier"] != "minecraft:player" {
            continue;
        }
        if found.is_some() {
            report.skip("entity", "multiple player definitions");
            return Ok(Some(Bindings::default()));
        }
        found = Some((
            file,
            entity["minecraft:client_entity"]["description"].take(),
        ));
    }
    let Some((file, description)) = found else {
        return Ok(None);
    };
    let path = file.strip_prefix(root)?.to_string_lossy();
    player_bindings(root, &path, &description, report)
}

fn player_bindings(
    root: &Path,
    path: &str,
    description: &Value,
    report: &mut AnimationReport,
) -> Result<Option<Bindings>> {
    let Some(scripts) = description["scripts"]["animate"].as_array() else {
        return Ok(None);
    };
    let mut bindings = Bindings::default();
    let mut controllers = None;
    ensure!(scripts.len() <= 512, "too many player animation bindings");
    for script in scripts {
        let Some((alias, trigger)) = action(script) else {
            report.skip(path, "unsupported animation script");
            continue;
        };
        let Some(id) = description["animations"][alias].as_str() else {
            report.skip(alias, "unknown player animation alias");
            continue;
        };
        let Some(trigger) = trigger else {
            report.skip(alias, "unsupported Molang condition");
            continue;
        };
        if id.starts_with("controller.animation.") && trigger == "always" {
            if controllers.is_none() {
                controllers = Some(Controllers::read(root, report)?);
            }
            let Some(rules) = controllers
                .as_ref()
                .and_then(|library| library.bindings(id))
            else {
                report.skip(alias, "missing or stateful player controller");
                continue;
            };
            for (name, condition) in rules {
                let Some(clip) = description["animations"][name]
                    .as_str()
                    .filter(|clip| clip.starts_with("animation.") && clip.len() <= 192)
                else {
                    report.skip(name, "unknown animation or nested controller");
                    continue;
                };
                bindings.add(clip, condition)?;
            }
        } else if id.starts_with("animation.") && id.len() <= 192 {
            bindings.add(id, trigger)?;
        } else {
            report.skip(alias, "unsupported player animation binding");
        }
    }
    Ok(Some(bindings))
}

fn bone(name: &str) -> Option<&'static str> {
    Some(match name.to_ascii_lowercase().replace('_', "").as_str() {
        "head" => "head",
        "body" | "torso" => "body",
        "leftarm" => "leftArm",
        "rightarm" => "rightArm",
        "leftleg" => "leftLeg",
        "rightleg" => "rightLeg",
        _ => return None,
    })
}

fn number(value: &Value, limit: f32) -> Option<f32> {
    // Exporters also write constant Molang values as strings. Parse only a
    // bounded floating point literal, never an expression or a query.
    let n = match value {
        Value::String(text) if text.len() <= 64 => text.trim().parse::<f32>().ok()?,
        _ => value.as_f64()? as f32,
    };
    (n.is_finite() && n.abs() <= limit).then_some(n)
}

fn keyframe(time: f32, value: &Value, scale: bool) -> Option<[f32; 4]> {
    if !(0.0..=MAX_LENGTH).contains(&time) {
        return None;
    }
    let v = if value.is_object() {
        if value.get("lerp_mode").is_some_and(|m| m != "linear")
            || value.get("pre").is_some_and(|pre| pre != &value["post"])
        {
            return None;
        }
        &value["post"]
    } else {
        value
    };
    if scale && !v.is_array() {
        let n = number(v, 16.0)?;
        return Some([time, n, n, n]);
    }
    let [x, y, z] = v.as_array()?.as_slice() else {
        return None;
    };
    let limit = if scale { 16.0 } else { 3600.0 };
    Some([
        time,
        number(x, limit)?,
        number(y, limit)?,
        number(z, limit)?,
    ])
}

fn frames(values: &Value, scale: bool, remaining: usize) -> Option<Vec<[f32; 4]>> {
    if remaining == 0 {
        return None;
    }
    if let Some(map) = values.as_object() {
        if map.is_empty() || map.len() > remaining {
            return None;
        }
        let mut keys = Vec::with_capacity(map.len());
        for (t, v) in map {
            keys.push(keyframe(t.parse().ok()?, v, scale)?);
        }
        keys.sort_by(|a, b| a[0].total_cmp(&b[0]));
        if keys.windows(2).any(|pair| pair[0][0] >= pair[1][0]) {
            return None;
        }
        Some(keys)
    } else {
        Some(vec![keyframe(0.0, values, scale)?])
    }
}

fn clip<'a>(id: &'a str, data: &Value, condition: &'static str, budget: usize) -> Option<Clip<'a>> {
    let playback = match data.get("loop") {
        Some(Value::Bool(true)) => "loop",
        Some(Value::Bool(false)) | None => "once",
        Some(Value::String(mode)) if mode == "hold_on_last_frame" => "hold",
        _ => return None,
    };
    if data.get("anim_time_update").is_some()
        || data.get("blend_weight").is_some()
        || data.get("start_delay").is_some()
        || data.get("loop_delay").is_some()
    {
        return None;
    }
    let mut remaining = budget;
    let mut end = 0.0f32;
    let mut channels = Vec::new();
    let mut seen = HashSet::new();
    for (part, values) in data["bones"].as_object()? {
        let bone = bone(part)?;
        if !seen.insert(bone) || values.get("relative_to").is_some() {
            return None;
        }
        for property in ["rotation", "position", "scale"] {
            if let Some(value) = values.get(property) {
                let keys = frames(value, property == "scale", remaining)?;
                remaining -= keys.len();
                end = end.max(keys.last()?[0]);
                channels.push(Channel {
                    bone,
                    property,
                    keys,
                });
            }
        }
    }
    if channels.is_empty() {
        return None;
    }
    let length = data
        .get("animation_length")
        .map_or(Some(end.max(0.05)), |v| number(v, MAX_LENGTH))?;
    if length < end || length <= 0.0 {
        return None;
    }
    let replace = data
        .get("override_previous_animation")
        .map_or(Some(false), Value::as_bool)?;
    Some(Clip {
        id,
        condition,
        playback,
        length,
        replace,
        channels,
    })
}

pub(super) fn files(root: &Path, directory: &str) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if !root.join(directory).try_exists()? {
        return Ok(files);
    }
    let mut dirs = vec![(confined(root, directory)?, 0)];
    let mut count = 0;
    while let Some((path, depth)) = dirs.pop() {
        for entry in fs::read_dir(path)? {
            count += 1;
            ensure!(count <= 1024 && depth <= 16, "too many animation paths");
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push((entry.path(), depth + 1));
            } else if kind.is_file() && entry.path().extension().is_some_and(|ext| ext == "json") {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

pub(super) fn convert(root: &Path, output: &Path, report: &mut AnimationReport) -> Result<()> {
    let bindings = bindings(root, report)?;
    // A later override can replace earlier channels. File names and object
    // key order must not change the playback order in scripts.animate.
    let mut clips = BTreeMap::new();
    let mut seen = HashSet::new();
    let mut budget = MAX_KEYS;
    let mut bytes = 0u64;
    for file in files(root, "animations")? {
        bytes = bytes.saturating_add(file.metadata()?.len());
        ensure!(
            bytes <= 32 * MAX_JSON_BYTES,
            "animation JSON exceeds 32 MiB"
        );
        let Ok(document) = bedrock_json::read::<Value>(&file) else {
            report.skip(
                &file.strip_prefix(root)?.to_string_lossy(),
                "cannot read bounded animation JSON",
            );
            continue;
        };
        let Some(animations) = document["animations"].as_object() else {
            continue;
        };
        for (id, data) in animations {
            let inferred = inferred_condition(id).map(|trigger| Binding { order: 0, trigger });
            let rules = bindings.as_ref().map_or(inferred.as_slice(), |map| {
                map.clips.get(id).map_or(&[][..], Vec::as_slice)
            });
            if rules.is_empty() {
                if bindings.is_none() && id.starts_with("animation.player.") {
                    report.skip(id, "no known player trigger");
                }
                continue;
            }
            if id.len() > 192 || clips.len() >= MAX_CLIPS || !seen.insert(id.clone()) {
                report.skip(id, "duplicate animation or clip limit reached");
                continue;
            }
            for rule in rules {
                if clips.len() >= MAX_CLIPS {
                    report.skip(id, "clip limit reached");
                    break;
                }
                let Some(track) = clip(id, data, rule.trigger, budget) else {
                    report.skip(
                        id,
                        "requires numeric linear keyframes on the six player bones",
                    );
                    break;
                };
                budget -= track.channels.iter().map(|c| c.keys.len()).sum::<usize>();
                clips.insert((rule.order, id.clone()), serde_json::to_value(track)?);
            }
        }
    }
    if !clips.is_empty() {
        let (names, tracks): (Vec<_>, Vec<_>) = clips
            .into_iter()
            .map(|((_, name), track)| (name, track))
            .unzip();
        report.player_clips = names;
        let destination = output.join("assets/sculith/player_animations.json");
        fs::create_dir_all(
            destination
                .parent()
                .context("missing player pack directory")?,
        )?;
        let bytes = serde_json::to_vec(&serde_json::json!({"version":1, "clips":tracks}))?;
        ensure!(
            bytes.len() as u64 <= MAX_JSON_BYTES,
            "player animation export exceeds 1 MiB"
        );
        fs::write(destination, bytes)?;
    }
    Ok(())
}
