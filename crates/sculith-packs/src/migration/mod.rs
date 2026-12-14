//! Project compatible Bedrock resources into the shared Java pack.
mod condition;
mod controller;
mod player;

use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    MAX_TEXTURES, TextureMap, TextureMapping, bedrock_json, confined, java_texture_path,
    read_texture, validate_png,
};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct AnimationReport {
    pub flipbooks: Vec<String>,
    pub player_clips: Vec<String>,
    pub skipped: Vec<String>,
}

impl AnimationReport {
    fn skip(&mut self, source: &str, reason: &str) {
        if self.skipped.len() < 32 {
            self.skipped.push(format!(
                "{}: {reason}",
                source.chars().take(128).collect::<String>()
            ));
        } else if self.skipped.len() == 32 {
            self.skipped
                .push("Additional unsupported animations omitted".into());
        }
    }
}

pub fn discover_textures<'a>(paths: impl Iterator<Item = &'a String>) -> Result<TextureMap> {
    let mut mapping = TextureMap::default();
    for path in paths {
        let Some(png) = path.strip_suffix(".png") else {
            continue;
        };
        let java = if let Some(name) = png.strip_prefix("textures/blocks/") {
            let name = match name {
                "grass_top" => "grass_block_top",
                "grass_side" => "grass_block_side",
                "log_oak" => "oak_log",
                "planks_oak" => "oak_planks",
                "log_oak_top" => "oak_log_top",
                "leaves_oak" => "oak_leaves",
                "water_still_grey" => "water_still",
                "water_flow_grey" => "water_flow",
                other => other,
            };
            format!("minecraft:block/{name}")
        } else if let Some(name) = png.strip_prefix("textures/items/") {
            format!("minecraft:item/{name}")
        } else {
            continue;
        };
        if java_texture_path(&java).is_err() {
            continue;
        }
        ensure!(
            mapping.textures.len() < MAX_TEXTURES,
            "automatic texture limit exceeded; supply a mapping"
        );
        mapping.textures.push(TextureMapping {
            bedrock: path.clone(),
            java,
        });
    }
    Ok(mapping)
}

pub fn convert(root: &Path, mapping: &TextureMap, output: &Path) -> Result<AnimationReport> {
    let mut report = AnimationReport::default();
    let path = "textures/flipbook_textures.json";
    if root.join(path).try_exists()? {
        let entries: Vec<Value> = bedrock_json::read(&confined(root, path)?)?;
        ensure!(entries.len() <= MAX_TEXTURES, "too many flipbook entries");
        for entry in &entries {
            let Some(name) = entry["flipbook_texture"].as_str() else {
                report.skip(path, "missing flipbook_texture");
                continue;
            };
            let name = name.strip_suffix(".png").unwrap_or(name);
            let png = format!("{name}.png");
            for texture in mapping.textures.iter().filter(|tex| tex.bedrock == png) {
                let data = read_texture(root, &png)?;
                let (width, height) = validate_png(&data)?;
                let Some(metadata) = flipbook(entry, width, height) else {
                    report.skip(
                        name,
                        "invalid frame sequence, duration or non-square sprite",
                    );
                    break;
                };
                let target = output
                    .join(java_texture_path(&texture.java)?)
                    .with_extension("png.mcmeta");
                ensure!(
                    !target.try_exists()?,
                    "duplicate flipbook for {}",
                    texture.java
                );
                fs::write(target, serde_json::to_vec(&metadata)?)?;
                report.flipbooks.push(texture.java.clone());
            }
        }
    }
    player::convert(root, output, &mut report).context("converting player animations")?;
    Ok(report)
}

fn flipbook(entry: &Value, width: u32, height: u32) -> Option<Value> {
    if width == 0 || !height.is_multiple_of(width) {
        return None;
    }
    let count = u64::from(height / width);
    let ticks = entry
        .get("ticks_per_frame")
        .map_or(Some(1), Value::as_u64)?;
    if !(1..=1024).contains(&count) || !(1..=65535).contains(&ticks) {
        return None;
    }
    let blend = entry
        .get("blend_frames")
        .map_or(Some(false), Value::as_bool)?;
    let mut animation = json!({ "frametime": ticks, "interpolate": blend });
    if let Some(sequence) = entry.get("frames") {
        let frames = sequence.as_array()?;
        if frames.is_empty() || frames.len() > 1024 {
            return None;
        }
        for frame in frames {
            if frame.as_u64()? >= count {
                return None;
            }
        }
        animation["frames"] = sequence.clone();
    }
    Some(json!({ "animation": animation }))
}
