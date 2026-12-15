#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! Explicit Bedrock textures, sounds and static models for vanilla Java.
//! Selected content is compiled explicitly; behaviors and animation remain separate.

mod bedrock_json;
pub mod bundle;
mod migration;
mod models;
pub mod protection;
mod sounds;

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{Cursor, Read},
    path::{Component, Path},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const MAX_JSON_BYTES: u64 = 1_048_576;
const MAX_TEXTURE_BYTES: u64 = 16 * 1_048_576;
const MAX_TOTAL_BYTES: usize = 256 * 1_048_576;
const MAX_TEXTURES: usize = 256;

#[derive(Debug, Deserialize)]
pub struct BedrockManifest {
    pub format_version: u32,
    pub header: Header,
    pub modules: Vec<Module>,
}

#[derive(Debug, Deserialize)]
pub struct Header {
    pub name: String,
    pub uuid: String,
    pub version: [u32; 3],
}

#[derive(Debug, Deserialize)]
pub struct Module {
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextureMap {
    /// Carry the authored Bedrock action-form layout for Sculith Companion.
    #[serde(default)]
    pub companion_forms: bool,
    /// Bitmap fonts compiled from an authored form. Each name selects sculith/fonts/<name>.json.
    #[serde(default)]
    pub form_fonts: Vec<String>,
    /// Project a Bedrock UI image as a grid of Java bitmap glyphs.
    #[serde(default)]
    pub bitmap_fonts: Vec<BitmapFontMapping>,
    #[serde(default)]
    pub textures: Vec<TextureMapping>,
    #[serde(default)]
    pub sounds: Vec<SoundMapping>,
    #[serde(default)]
    pub models: Vec<ModelMapping>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BitmapFontMapping {
    pub bedrock: String,
    pub java: String,
    pub ascent: i32,
    pub chars: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextureMapping {
    /// Relative PNG path in the Bedrock pack, e.g. textures/blocks/stone.png.
    pub bedrock: String,
    /// Java resource identifier without .png, e.g. minecraft:block/stone.
    pub java: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SoundMapping {
    /// Existing native event in `sounds/sound_definitions.json`.
    pub bedrock: String,
    /// Canonical API name and Java event, e.g. `sculith:demo_tone`.
    pub java: String,
    /// The first Vorbis clip used by the native event.
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelMapping {
    pub bedrock: String,
    pub java: String,
    pub entity: String,
    pub geometry: String,
    pub texture: String,
    pub controller: String,
    /// Optional Bedrock-only alternate render geometry and baked card atlas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lod: Option<ModelLodMapping>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelLodMapping {
    pub simplified_geometry: String,
    pub impostor_geometry: String,
    pub impostor_texture: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ConversionReport {
    pub bedrock_pack_uuid: String,
    pub bedrock_pack_version: [u32; 3],
    pub java_pack_format: u32,
    pub java_pack_format_minor: u32,
    #[serde(default)]
    pub companion_forms: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub form_fonts: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub form_icons: BTreeMap<String, String>,
    pub converted_textures: usize,
    #[serde(default)]
    pub java_override: bool,
    #[serde(default)]
    pub animations: migration::AnimationReport,
    pub converted_sounds: Vec<SoundMapping>,
    pub converted_models: Vec<ModelMapping>,
    pub scope: String,
    pub limitations: Vec<String>,
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let data = read_bounded(path, MAX_JSON_BYTES)?;
    parse_json(&data).with_context(|| format!("invalid JSON in {}", path.display()))
}

fn parse_json<T: DeserializeOwned>(data: &[u8]) -> serde_json::Result<T> {
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    serde_json::from_slice(data)
}

pub fn convert(
    input: &Path,
    mapping: &Path,
    output: &Path,
    pack_format: u32,
    pack_format_minor: u32,
) -> Result<ConversionReport> {
    let mapping = read_json(mapping)?;
    convert_with_mapping(
        input,
        &mapping,
        output,
        pack_format,
        pack_format_minor,
        false,
    )
}

#[expect(clippy::too_many_lines, reason = "one bounded conversion transaction")]
fn convert_with_mapping(
    input: &Path,
    mapping: &TextureMap,
    output: &Path,
    pack_format: u32,
    pack_format_minor: u32,
    java_override: bool,
) -> Result<ConversionReport> {
    ensure!(pack_format > 0, "Java pack format must be positive");
    let root = input
        .canonicalize()
        .context("Bedrock pack directory is missing")?;
    ensure!(root.is_dir(), "Bedrock pack input must be a directory");
    ensure!(
        !output.try_exists()?,
        "output already exists; choose a new directory"
    );
    let name = output
        .file_name()
        .context("output must name a new directory")?;
    ensure!(
        matches!(
            Path::new(name).components().next(),
            Some(Component::Normal(_))
        ),
        "invalid output name"
    );
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent
        .canonicalize()
        .context("output parent directory must exist")?;
    ensure!(
        !parent.starts_with(&root),
        "output must be outside the source pack"
    );
    let destination = parent.join(name);
    let manifest_path = confined(&root, "manifest.json")?;
    let manifest: BedrockManifest = bedrock_json::read(&manifest_path)?;
    ensure!(
        manifest.format_version == 2,
        "only Bedrock manifest format_version 2 is supported"
    );
    uuid::Uuid::parse_str(&manifest.header.uuid).context("invalid Bedrock header UUID")?;
    ensure!(
        !manifest.modules.is_empty(),
        "Bedrock resource pack needs a resources module"
    );
    ensure!(
        manifest.modules.iter().all(|m| m.kind == "resources"),
        "only resource packs can be converted; behavior/script modules are unsupported"
    );
    ensure!(
        java_override
            || root.join("entity/player.entity.json").is_file()
            || root.join("animations").is_dir()
            || mapping.companion_forms
            || !mapping.form_fonts.is_empty()
            || !mapping.bitmap_fonts.is_empty()
            || !mapping.textures.is_empty()
            || !mapping.sounds.is_empty()
            || !mapping.models.is_empty(),
        "content mapping is empty"
    );
    ensure!(
        mapping.textures.len() <= MAX_TEXTURES,
        "at most {MAX_TEXTURES} textures per conversion"
    );

    // All writes are staged. Errors leave both the original pack and output untouched.
    let stage = tempfile::Builder::new()
        .prefix(".sculith-pack-")
        .tempdir_in(&parent)?;
    let mut targets = HashSet::new();
    let mut form_icons = BTreeMap::new();
    let mut total_bytes = 0;
    for entry in &mapping.textures {
        let target = java_texture_path(&entry.java)?;
        ensure!(
            targets.insert(target.clone()),
            "duplicate Java target: {}",
            entry.java
        );
        let bytes = read_texture(&root, &entry.bedrock)?;
        total_bytes += bytes.len();
        ensure!(
            total_bytes <= MAX_TOTAL_BYTES,
            "texture pack exceeds 256 MiB"
        );
        validate_png(&bytes).with_context(|| format!("invalid PNG: {}", entry.bedrock))?;
        let file = stage.path().join(target);
        fs::create_dir_all(file.parent().context("missing texture parent")?)?;
        fs::write(file, bytes)?;
        if let Some(sprite) = entry.java.strip_prefix("minecraft:gui/sprites/dialog/")
            && let Some(texture) = entry.bedrock.strip_suffix(".png")
        {
            form_icons
                .entry(texture.to_owned())
                .or_insert_with(|| format!("minecraft:dialog/{sprite}"));
        }
    }

    if mapping.companion_forms {
        let source = confined(&root, "ui/server_form.json")?;
        let bytes = read_bounded(&source, 128 * 1024)?;
        let form: serde_json::Value =
            serde_json::from_slice(&bytes).context("invalid Bedrock server_form.json")?;
        ensure!(
            form.get("namespace").and_then(serde_json::Value::as_str) == Some("server_form"),
            "expected the Bedrock server_form namespace"
        );
        let directory = stage.path().join("assets/sculith/bedrock_ui");
        fs::create_dir_all(&directory)?;
        fs::write(directory.join("server_form.json"), bytes)?;
    }

    ensure!(
        mapping.form_fonts.len() + mapping.bitmap_fonts.len() <= 32,
        "too many form fonts"
    );
    for name in &mapping.form_fonts {
        install_form_font(&root, stage.path(), name, &mut targets)?;
    }
    for font in &mapping.bitmap_fonts {
        install_bitmap_font(&root, stage.path(), font, &mut targets, &mut total_bytes)?;
    }
    sounds::convert(&root, &mapping.sounds, stage.path(), &mut total_bytes)?;

    models::convert(&root, &mapping.models, stage.path(), &mut total_bytes)?;
    let animations = if java_override {
        migration::AnimationReport::default()
    } else {
        migration::convert(&root, mapping, stage.path())?
    };
    let report = ConversionReport {
        java_override,
        animations,
        bedrock_pack_uuid: manifest.header.uuid,
        bedrock_pack_version: manifest.header.version,
        java_pack_format: pack_format,
        java_pack_format_minor: pack_format_minor,
        companion_forms: mapping.companion_forms,
        form_icons,
        converted_textures: mapping.textures.len(),
        converted_sounds: mapping.sounds.clone(),
        converted_models: mapping.models.clone(),
        scope: if java_override {
            "authored Java pack with separate Bedrock delivery"
        } else if !mapping.form_fonts.is_empty() || !mapping.bitmap_fonts.is_empty() {
            "mapped textures, bitmap form fonts, sounds and static models for stock Java"
        } else if mapping.companion_forms {
            "mapped textures, sounds, static models and an authored Bedrock form for Sculith Companion"
        } else {
            "explicit PNG overrides, Vorbis sound events and static cuboid models"
        }.into(),
        form_fonts: mapping
            .form_fonts
            .iter()
            .cloned()
            .chain(mapping.bitmap_fonts.iter().map(|font| font.java.clone()))
            .collect(),
        limitations: vec![
            "Block and item PNGs use automatic paths unless an explicit mapping is present. Sounds and static geometry require mappings.".into(),
            "PNG overrides target existing textures; custom sound events and presentation-only item models are registered by the pack.".into(),
            "Java reads flipbook textures directly. Player bone tracks require Sculith Companion. Arbitrary Molang and custom skeletons stay on Bedrock.".into(),
            "Sound clips support positive scalar volume and pitch, positive integer weights and streaming.".into(),
            "Asset conversion does not register new gameplay blocks/items; archive delivery is configured separately.".into(),
        ],
    };
    let metadata = serde_json::json!({"pack": {
        "description": format!("{} — Sculith content conversion", manifest.header.name),
        "pack_format": pack_format,
        "min_format": [pack_format, pack_format_minor],
        "max_format": if (pack_format, pack_format_minor) == (97, 1) {
            [104, 0]
        } else {
            [pack_format, pack_format_minor]
        }
    }});
    fs::write(
        stage.path().join("pack.mcmeta"),
        serde_json::to_vec_pretty(&metadata)?,
    )?;
    fs::write(
        stage.path().join("sculith-conversion.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    fs::rename(stage.path(), destination)
        .context("could not move completed Java pack into output")?;
    Ok(report)
}

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "source must be a regular file: {}",
        path.display()
    );
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= limit,
        "file exceeds {limit} bytes: {}",
        path.display()
    );
    Ok(data)
}

fn confined(root: &Path, relative: &str) -> Result<std::path::PathBuf> {
    ensure!(
        !relative.contains('\\') && !relative.is_empty(),
        "invalid source path"
    );
    ensure!(
        Path::new(relative)
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "source paths must be relative and cannot contain '..'"
    );
    let path = root
        .join(relative)
        .canonicalize()
        .with_context(|| format!("source missing: {relative}"))?;
    ensure!(
        path.starts_with(root),
        "source symlink escapes the Bedrock pack"
    );
    Ok(path)
}

fn java_texture_path(id: &str) -> Result<String> {
    let (namespace, texture) = id
        .split_once(':')
        .context("Java texture must be namespace:block/name or namespace:item/name")?;
    ensure!(
        !namespace.is_empty()
            && namespace
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b)),
        "invalid Java namespace"
    );
    ensure!(
        texture.starts_with("block/")
            || texture.starts_with("item/")
            || (namespace == "sculith" && texture.starts_with("ui/"))
            || (namespace == "minecraft" && texture.starts_with("gui/sprites/dialog/")),
        "expected a block/, item/, sculith:ui/ or minecraft:gui/sprites/dialog/ texture"
    );
    ensure!(
        !Path::new(texture)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("png")),
        "Java resource IDs must omit .png"
    );
    ensure!(
        texture
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_/.-".contains(&b)),
        "invalid Java texture ID"
    );
    if texture
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        bail!("invalid Java texture path");
    }
    Ok(format!("assets/{namespace}/textures/{texture}.png"))
}

fn read_texture(root: &Path, path: &str) -> Result<Vec<u8>> {
    ensure!(
        path.starts_with("textures/")
            && Path::new(path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("png")),
        "Bedrock textures must be PNG files under textures/"
    );
    read_bounded(&confined(root, path)?, MAX_TEXTURE_BYTES)
}

fn install_bitmap_font(
    root: &Path,
    stage: &Path,
    font: &BitmapFontMapping,
    targets: &mut HashSet<String>,
    total_bytes: &mut usize,
) -> Result<()> {
    validate_resource_id(&font.java).map_err(anyhow::Error::msg)?;
    let (namespace, name) = font.java.split_once(':').context("invalid form font ID")?;
    let target = format!("assets/{namespace}/font/{name}.json");
    let texture = format!("assets/{namespace}/textures/font/{name}.png");
    ensure!(
        targets.insert(target.clone()) && targets.insert(texture.clone()),
        "duplicate bitmap font: {}",
        font.java
    );
    let bytes = read_texture(root, &font.bedrock)?;
    let (width, height) =
        validate_png(&bytes).with_context(|| format!("invalid PNG: {}", font.bedrock))?;
    let rows = u32::try_from(font.chars.len())?;
    let columns = u32::try_from(font.chars.first().map_or(0, |row| row.chars().count()))?;
    ensure!(
        rows > 0
            && columns > 0
            && width.is_multiple_of(columns)
            && height.is_multiple_of(rows)
            && font
                .chars
                .iter()
                .all(|row| row.chars().count() == columns as usize),
        "bitmap font {} must describe a rectangular grid matching its PNG",
        font.java
    );
    let glyph_height = height / rows;
    ensure!(
        (-4096..=i32::try_from(glyph_height)?).contains(&font.ascent),
        "bitmap font {} ascent exceeds its glyph height",
        font.java
    );
    *total_bytes += bytes.len();
    ensure!(
        *total_bytes <= MAX_TOTAL_BYTES,
        "texture pack exceeds 256 MiB"
    );
    let document = serde_json::json!({"providers": [{
        "type": "bitmap",
        "file": format!("{namespace}:font/{name}.png"),
        "height": glyph_height,
        "ascent": font.ascent,
        "chars": &font.chars,
    }]});
    let target = stage.join(target);
    let texture = stage.join(texture);
    fs::create_dir_all(target.parent().context("missing font parent")?)?;
    fs::create_dir_all(texture.parent().context("missing font texture parent")?)?;
    fs::write(texture, bytes)?;
    fs::write(target, serde_json::to_vec(&document)?)?;
    Ok(())
}

fn install_form_font(
    root: &Path,
    stage: &Path,
    name: &str,
    targets: &mut HashSet<String>,
) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'_'),
        "invalid form font name"
    );
    let target = format!("assets/sculith/font/{name}.json");
    ensure!(
        targets.insert(target.clone()),
        "duplicate form font: {name}"
    );
    let source = confined(root, &format!("sculith/fonts/{name}.json"))?;
    let bytes = read_bounded(&source, 128 * 1024)?;
    let font: serde_json::Value = serde_json::from_slice(&bytes)?;
    let providers = font["providers"]
        .as_array()
        .context("form font needs providers")?;
    ensure!(
        !providers.is_empty() && providers.len() <= 128,
        "invalid font provider count"
    );
    for provider in providers {
        match provider["type"].as_str() {
            Some("bitmap") => {
                let file = provider["file"]
                    .as_str()
                    .and_then(|id| id.strip_suffix(".png"))
                    .context("bitmap font provider needs a PNG")?;
                ensure!(
                    file.starts_with("sculith:ui/") && targets.contains(&java_texture_path(file)?),
                    "form font references an unmapped UI texture: {file}"
                );
            }
            Some("space") => {}
            _ => bail!("unsupported form font provider"),
        }
    }
    fs::create_dir_all(stage.join("assets/sculith/font"))?;
    fs::write(stage.join(target), bytes)?;
    Ok(())
}

fn validate_png(bytes: &[u8]) -> Result<(u32, u32)> {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info()?;
    let (width, height) = (reader.info().width, reader.info().height);
    ensure!(
        width <= 4096 && height <= 4096,
        "PNG dimensions exceed 4096x4096"
    );
    let size = reader
        .output_buffer_size()
        .context("PNG output size overflow")?;
    ensure!(size <= 64 * 1_048_576, "decoded PNG exceeds 64 MiB");
    reader.next_frame(&mut vec![0; size])?;
    ensure!(
        reader.info().animation_control.is_none(),
        "APNG animation is unsupported"
    );
    reader.finish()?;
    Ok((width, height))
}

/// Validates a resource identifier used by the generated Java pack.
pub fn validate_resource_id(id: &str) -> Result<(), String> {
    let valid = || {
        let (namespace, path) = id.split_once(':')?;
        if id.len() > 128
            || namespace.is_empty()
            || namespace == "."
            || namespace == ".."
            || !namespace
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b))
            || !path
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_/.-".contains(&b))
            || path
                .split('/')
                .any(|p| p.is_empty() || p == "." || p == "..")
        {
            return None;
        }
        Some(())
    };
    valid().ok_or_else(|| {
        "resource ID requires namespace:path, at most 128 bytes without traversal".into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("bedrock");
        fs::create_dir_all(root.join("textures/blocks")).unwrap();
        fs::write(root.join("manifest.json"), br#"{
            "format_version":2,"header":{"name":"test","uuid":"0c10d423-a80a-49af-bc03-854b613ab2d7","version":[1,0,0]},
            "modules":[{"type":"resources"}]
        }"#).unwrap();
        let bytes = {
            let mut bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[80, 160, 80]).unwrap();
            writer.finish().unwrap();
            bytes
        };
        fs::write(root.join("textures/blocks/stone.png"), bytes).unwrap();
        fs::write(dir.path().join("map.json"), br#"{"textures":[{"bedrock":"textures/blocks/stone.png","java":"minecraft:block/stone"}]}"#).unwrap();
        dir
    }

    fn run(dir: &tempfile::TempDir) -> Result<ConversionReport> {
        convert(
            &dir.path().join("bedrock"),
            &dir.path().join("map.json"),
            &dir.path().join("java"),
            99,
            0,
        )
    }

    #[test]
    fn opted_in_companion_receives_the_native_layout_bytes() {
        let dir = fixture();
        let ui = dir.path().join("bedrock/ui");
        fs::create_dir(&ui).unwrap();
        let source =
            br#"{ "namespace": "server_form", "offer": {"type":"panel", "size":[73,24]} }"#;
        fs::write(ui.join("server_form.json"), source).unwrap();
        fs::write(dir.path().join("map.json"), br#"{"companion_forms":true}"#).unwrap();
        assert!(run(&dir).unwrap().companion_forms);
        assert_eq!(
            fs::read(
                dir.path()
                    .join("java/assets/sculith/bedrock_ui/server_form.json")
            )
            .unwrap(),
            source
        );
    }

    #[test]
    fn converts_png_and_writes_format_and_explicit_limitations() {
        let dir = fixture();
        let report = run(&dir).unwrap();
        assert_eq!(report.converted_textures, 1);
        assert_eq!(
            fs::read(dir.path().join("bedrock/textures/blocks/stone.png")).unwrap(),
            fs::read(
                dir.path()
                    .join("java/assets/minecraft/textures/block/stone.png")
            )
            .unwrap()
        );
        let meta: serde_json::Value = read_json(&dir.path().join("java/pack.mcmeta")).unwrap();
        assert_eq!(meta["pack"]["min_format"], serde_json::json!([99, 0]));
        assert_eq!(meta["pack"]["pack_format"], 99);
        assert!(report.limitations.len() >= 4);
        assert!(run(&dir).is_err(), "existing packs must not be overwritten");
    }

    #[test]
    fn serves_the_mapped_form_font_and_requires_its_atlas() {
        let dir = fixture();
        let root = dir.path().join("bedrock");
        fs::create_dir_all(root.join("sculith/fonts")).unwrap();
        let font = br#"{"providers":[{"type":"bitmap","file":"sculith:ui/row.png","ascent":1,"chars":["x"]}]}"#;
        fs::write(root.join("sculith/fonts/guild.json"), font).unwrap();
        let mapping = dir.path().join("map.json");
        let mut data = serde_json::json!({"form_fonts":["guild"],"textures":[
            {"bedrock":"textures/blocks/stone.png","java":"sculith:ui/other"}]});
        fs::write(&mapping, data.to_string()).unwrap();
        assert!(run(&dir).is_err());
        assert!(!dir.path().join("java").exists());
        data["textures"][0]["java"] = serde_json::json!("sculith:ui/row");
        fs::write(mapping, data.to_string()).unwrap();
        assert_eq!(run(&dir).unwrap().form_fonts, ["guild"]);
        assert_eq!(
            fs::read(dir.path().join("java/assets/sculith/font/guild.json")).unwrap(),
            font
        );
    }

    #[test]
    fn converts_bitmap_glyphs_and_dialog_sprites() {
        let dir = fixture();
        let mapping = dir.path().join("map.json");
        let mut data = serde_json::json!({
            "bitmap_fonts": [{
                "bedrock": "textures/blocks/stone.png",
                "java": "sculith:intro/engine",
                "ascent": 1,
                "chars": ["\u{e100}", "\u{e101}"],
            }],
            "textures": [{
                "bedrock": "textures/blocks/stone.png",
                "java": "minecraft:gui/sprites/dialog/warning_button",
            }],
        });
        fs::write(&mapping, data.to_string()).unwrap();
        assert!(
            run(&dir)
                .unwrap_err()
                .to_string()
                .contains("rectangular grid")
        );
        assert!(!dir.path().join("java").exists());
        data["bitmap_fonts"][0]["chars"] = serde_json::json!(["\u{e100}"]);
        fs::write(mapping, data.to_string()).unwrap();
        let report = run(&dir).unwrap();
        assert_eq!(report.form_fonts, ["sculith:intro/engine"]);
        assert_eq!(
            report.form_icons["textures/blocks/stone"],
            "minecraft:dialog/warning_button"
        );
        let java = dir.path().join("java/assets");
        let font: serde_json::Value =
            read_json(&java.join("sculith/font/intro/engine.json")).unwrap();
        assert_eq!(
            font["providers"],
            serde_json::json!([{
                "type": "bitmap",
                "file": "sculith:font/intro/engine.png",
                "height": 1,
                "ascent": 1,
                "chars": ["\u{e100}"],
            }])
        );
        let atlas = fs::read(dir.path().join("bedrock/textures/blocks/stone.png")).unwrap();
        assert_eq!(
            fs::read(java.join("sculith/textures/font/intro/engine.png")).unwrap(),
            atlas
        );
        assert_eq!(
            fs::read(java.join("minecraft/textures/gui/sprites/dialog/warning_button.png"))
                .unwrap(),
            atlas
        );
    }

    #[test]
    fn rejects_malformed_png_without_partial_output() {
        let dir = fixture();
        fs::write(
            dir.path().join("bedrock/textures/blocks/stone.png"),
            b"not a png",
        )
        .unwrap();
        assert!(run(&dir).is_err());
        assert!(!dir.path().join("java").exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn rejects_behavior_pack_and_duplicate_targets() {
        let dir = fixture();
        fs::write(
            dir.path().join("map.json"),
            br#"{"textures":[
            {"bedrock":"textures/blocks/stone.png","java":"minecraft:block/stone"},
            {"bedrock":"textures/blocks/stone.png","java":"minecraft:block/stone"}] }"#,
        )
        .unwrap();
        assert!(run(&dir).unwrap_err().to_string().contains("duplicate"));
        fs::write(dir.path().join("bedrock/manifest.json"), br#"{
            "format_version":2,"header":{"name":"test","uuid":"0c10d423-a80a-49af-bc03-854b613ab2d7","version":[1,0,0]},
            "modules":[{"type":"data"}]}"#).unwrap();
        assert!(
            run(&dir)
                .unwrap_err()
                .to_string()
                .contains("behavior/script")
        );
    }

    #[test]
    fn rejects_source_and_target_traversal() {
        let dir = fixture();
        let root = dir.path().join("bedrock").canonicalize().unwrap();
        for source in [
            "../map.json",
            "/etc/passwd",
            "textures/../../map.json",
            "textures\\stone.png",
        ] {
            assert!(confined(&root, source).is_err());
        }
        for id in [
            "minecraft:block/../../pack",
            "../minecraft:block/stone",
            "minecraft:item//x",
            "minecraft:block/x.png",
            "minecraft:block/",
            "minecraft:block/STONE",
        ] {
            assert!(java_texture_path(id).is_err(), "{id}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_source_symlink_outside_pack() {
        let dir = fixture();
        let source = dir.path().join("bedrock/textures/blocks/stone.png");
        fs::remove_file(&source).unwrap();
        std::os::unix::fs::symlink(dir.path().join("map.json"), source).unwrap();
        assert!(
            run(&dir)
                .unwrap_err()
                .to_string()
                .contains("symlink escapes")
        );
    }
}
