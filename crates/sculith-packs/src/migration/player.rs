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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    catmullrom: Vec<bool>,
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
    let lower = compact.to_ascii_lowercase();
    let key = lower.as_str();
    if matches!(key, "1" | "1.0" | "true") {
        return Some("always");
    }
    let (key, negative) = key
        .strip_prefix('!')
        .map_or((key, false), |rest| (rest, true));
    let key = key
        .strip_prefix("query.")
        .or_else(|| key.strip_prefix("q."))
        .unwrap_or(key);
    if !negative {
        match key {
            "ground_speed>0"
            | "ground_speed>0.0"
            | "modified_move_speed>0"
            | "modified_move_speed>0.0" => return Some("moving"),
            "ground_speed==0"
            | "ground_speed==0.0"
            | "modified_move_speed==0"
            | "modified_move_speed==0.0" => return Some("idle"),
            _ => {}
        }
    }
    // Accept comparisons only for known boolean queries. Do not evaluate
    // Molang expressions or convert a partial predicate to an unconditional one.
    let (query, inverted) = match key.split_once("==") {
        None => (key, negative),
        Some((query, "1" | "1.0" | "true")) => (query, negative),
        Some((query, "0" | "0.0" | "false")) => (query, !negative),
        _ => return None,
    };
    Some(match (query, inverted) {
        ("is_moving", true) => "idle",
        ("is_on_ground", true) => "airborne",
        ("is_moving", false) => "moving",
        ("is_on_ground", false) => "grounded",
        ("is_sprinting", false) => "sprinting",
        ("is_sneaking", false) => "crouching",
        ("is_swimming", false) => "swimming",
        ("is_gliding", false) => "gliding",
        ("is_sleeping", false) => "sleeping",
        ("is_using_item", false) => "using",
        ("is_riding", false) => "riding",
        _ => return None,
    })
}

pub(super) fn combined(left: &'static str, right: &'static str) -> Option<&'static str> {
    match (left, right) {
        ("always", other) | (other, "always") => Some(other),
        (a, b) if a == b => Some(a),
        _ => None,
    }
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
        if id.starts_with("controller.animation.") {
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
                let Some(condition) = combined(trigger, condition) else {
                    report.skip(name, "multiple simultaneous animation conditions");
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
    let limit = if scale { 16.0 } else { 3600.0 };
    let axes = match value {
        Value::Array(items) => items.as_slice(),
        scalar => std::slice::from_ref(scalar),
    };
    match axes {
        [uniform] => {
            let v = number(uniform, limit)?;
            Some([time, v, v, v])
        }
        [x, y, z] => Some([
            time,
            number(x, limit)?,
            number(y, limit)?,
            number(z, limit)?,
        ]),
        _ => None,
    }
}

fn channel(
    bone: &'static str,
    property: &'static str,
    values: &Value,
    remaining: usize,
) -> Option<Channel> {
    if remaining == 0 {
        return None;
    }
    let scale = property == "scale";
    let Some(map) = values.as_object() else {
        return Some(Channel {
            bone,
            property,
            keys: vec![keyframe(0.0, values, scale)?],
            catmullrom: Vec::new(),
        });
    };
    if map.is_empty() || map.len() > remaining {
        return None;
    }
    let mut sorted = Vec::with_capacity(map.len());
    for (t, value) in map {
        let time = t.parse::<f32>().ok()?;
        if !(0.0..=MAX_LENGTH).contains(&time) {
            return None;
        }
        sorted.push((time, value));
    }
    sorted.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));

    let mut keys = Vec::<[f32; 4]>::with_capacity(map.len());
    let mut catmullrom = Vec::with_capacity(map.len());
    for (time, value) in sorted {
        if keys.last().is_some_and(|key| key[0] >= time) {
            return None;
        }
        let smooth = match value.get("lerp_mode") {
            None => false,
            Some(mode) if mode == "linear" => false,
            Some(mode) if mode == "catmullrom" => true,
            Some(_) => return None,
        };
        let post = keyframe(time, value.get("post").unwrap_or(value), scale)?;
        if let Some(before) = value.get("pre") {
            let mut pre = keyframe(time, before, scale)?;
            // Companion samples f32 seconds. The instant just before the key
            // and the key itself have no representable time between them.
            let prior = time.next_down();
            if pre != post && prior >= 0.0 && keys.last().is_none_or(|key| key[0] < prior) {
                if keys.len() + 2 > remaining {
                    return None;
                }
                pre[0] = prior;
                keys.push(pre);
                catmullrom.push(smooth);
            }
        }
        if keys.len() >= remaining {
            return None;
        }
        keys.push(post);
        catmullrom.push(smooth);
    }
    // Keep linear tracks byte-compatible and retain the original key budget.
    if !catmullrom.contains(&true) {
        catmullrom.clear();
    }
    Some(Channel {
        bone,
        property,
        keys,
        catmullrom,
    })
}

fn clip<'a>(id: &'a str, data: &Value, condition: &'static str, budget: usize) -> Option<Clip<'a>> {
    let playback = match data.get("loop") {
        Some(Value::Bool(true)) => "loop",
        Some(Value::Bool(false)) | None => "once",
        Some(Value::String(mode)) if mode == "hold_on_last_frame" => "hold",
        _ => return None,
    };
    if data.get("anim_time_update").is_some()
        || [
            ("blend_weight", 1.0),
            ("start_delay", 0.0),
            ("loop_delay", 0.0),
        ]
        .iter()
        .any(|(key, default)| {
            data.get(*key)
                .is_some_and(|v| number(v, 1.0) != Some(*default))
        })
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
                let track = channel(bone, property, value, remaining)?;
                remaining -= track.keys.len();
                end = end.max(track.keys.last()?[0]);
                channels.push(track);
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
                        "requires bounded numeric linear or Catmull-Rom keys on the six player bones",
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

#[cfg(test)]
mod tests {
    use super::channel;
    use serde_json::json;

    #[test]
    fn discontinuities_count_towards_the_shared_keyframe_limit() {
        let data = json!({"0":1,"0.5":{"pre":1,"post":2},"1":1});
        assert!(channel("head", "scale", &data, 3).is_none());
        assert_eq!(
            channel("head", "scale", &data, 4).map(|c| c.keys.len()),
            Some(4)
        );
        let start = json!({"0":{"pre":3,"post":1},"1":{"pre":[2],"post":2}});
        assert_eq!(
            channel("head", "scale", &start, 2).map(|c| c.keys),
            Some(vec![[0.0, 1.0, 1.0, 1.0], [1.0, 2.0, 2.0, 2.0]])
        );
        let t = 1.0f32.next_down().to_string();
        let adjacent = json!({ (t):1, "1":{"pre":2,"post":3} });
        assert_eq!(
            channel("head", "scale", &adjacent, 2).map(|c| c.keys.len()),
            Some(2)
        );
    }
}
