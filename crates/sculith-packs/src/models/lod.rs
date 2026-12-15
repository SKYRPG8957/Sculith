//! Bedrock-only render tiers; Java always compiles the original geometry.
use super::{Geometry, elements, read_geometry, texture_dimensions};
use crate::{MAX_TOTAL_BYTES, ModelLodMapping, confined, read_bounded};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path};

pub(super) const CONTROLLER: &str = "controller.render.sculith_lod";

const SIMPLE_AT_VIEW: f64 = 0.25;
const IMPOSTOR_AT_VIEW: f64 = 0.5;
const VIEW_FRACTION: &str =
    "(query.distance_from_camera / (16.0 * math.max(1.0, query.client_max_render_distance)))";

// The camera-distance query is in world units; the client view distance is in chunks.
pub(super) fn validate_manifest(root: &Path) -> Result<()> {
    let manifest: Value = crate::bedrock_json::read(&confined(root, "manifest.json")?)?;
    let version: [u32; 3] =
        serde_json::from_value(manifest["header"]["min_engine_version"].clone())
            .context("dynamic Bedrock LOD requires header.min_engine_version >= [1, 21, 50]")?;
    ensure!(
        version >= [1, 21, 50],
        "dynamic Bedrock LOD requires header.min_engine_version >= [1, 21, 50]"
    );
    Ok(())
}

pub(super) fn controller() -> Value {
    json!({
        "format_version": "1.8.0",
        "render_controllers": {
            "controller.render.sculith_lod": {
                "arrays": {
                    "geometries": {"Array.sculith_lod_geometries": ["Geometry.full", "Geometry.simplified", "Geometry.impostor"]},
                    "textures": {"Array.sculith_lod_textures": ["Texture.full", "Texture.impostor"]}
                },
                "geometry": format!("Array.sculith_lod_geometries[{VIEW_FRACTION} < {SIMPLE_AT_VIEW} ? 0 : ({VIEW_FRACTION} < {IMPOSTOR_AT_VIEW} ? 1 : 2)]"),
                "materials": [{"*": "Material.default"}],
                "textures": [format!("Array.sculith_lod_textures[{VIEW_FRACTION} < {IMPOSTOR_AT_VIEW} ? 0 : 1]")]
            }
        }
    })
}

pub(super) fn apply(
    root: &Path,
    mapping: &ModelLodMapping,
    full: &Geometry,
    description: &mut Value,
    total: &mut usize,
) -> Result<()> {
    ensure!(
        valid_path(&mapping.simplified_geometry, "models/entity/", "json")
            && valid_path(&mapping.impostor_geometry, "models/entity/", "json")
            && valid_path(&mapping.impostor_texture, "textures/", "png"),
        "invalid Bedrock LOD asset path"
    );
    let simple = read_geometry(root, &mapping.simplified_geometry)?;
    let impostor = read_geometry(root, &mapping.impostor_geometry)?;
    let id = &full.description.identifier;
    ensure!(
        simple.description.identifier == format!("{id}.simplified")
            && impostor.description.identifier == format!("{id}.impostor"),
        "LOD geometry IDs must be derived from the full geometry ID"
    );
    ensure!(
        simple.description.texture_width == full.description.texture_width
            && simple.description.texture_height == full.description.texture_height,
        "simplified geometry must use the full texture dimensions"
    );
    let complexity = |geometry: &Geometry| {
        let cubes = geometry.bones.iter().flat_map(|b| &b.cubes);
        cubes.fold((0, 0), |(parts, faces), cube| {
            (parts + 1, faces + cube.uv.len())
        })
    };
    let (full_parts, full_faces) = complexity(full);
    let (simple_parts, simple_faces) = complexity(&simple);
    ensure!(
        simple_parts < full_parts && simple_faces < full_faces && simple_parts <= 32,
        "simplified geometry must have fewer cuboids and faces (at most 32 cuboids)"
    );
    elements(&simple)?;
    validate_impostor(&impostor)?;

    let png = read_bounded(&confined(root, &mapping.impostor_texture)?, 16 * 1_048_576)?;
    ensure!(
        texture_dimensions(&png, false)?
            == (
                impostor.description.texture_width,
                impostor.description.texture_height
            ),
        "impostor geometry and PNG dimensions differ"
    );
    *total = total
        .checked_add(png.len())
        .context("converted content byte count overflow")?;
    ensure!(
        *total <= MAX_TOTAL_BYTES,
        "converted content exceeds 256 MiB"
    );

    let full_texture = description["textures"]["default"]
        .as_str()
        .context("missing full LOD texture")?
        .to_owned();
    description["geometry"] = json!({
        "full": id,
        "simplified": simple.description.identifier,
        "impostor": impostor.description.identifier,
    });
    description["textures"] = json!({
        "full": full_texture,
        "impostor": mapping.impostor_texture.strip_suffix(".png").context("PNG required")?,
    });
    description["render_controllers"] = json!([CONTROLLER]);
    Ok(())
}

fn valid_path(path: &str, prefix: &str, extension: &str) -> bool {
    // Asset identifiers must match the namespace paths the pack exports verbatim.
    path.starts_with(prefix)
        && Path::new(path)
            .extension()
            .is_some_and(|ext| ext == extension)
}

fn validate_impostor(impostor: &Geometry) -> Result<()> {
    elements(impostor)?;
    let cubes = impostor
        .bones
        .iter()
        .flat_map(|b| &b.cubes)
        .collect::<Vec<_>>();
    ensure!(
        cubes.len() == 2,
        "impostor needs exactly two crossed textured cards"
    );
    let mut axes = BTreeSet::new();
    for cube in cubes {
        let axis = if cube.uv.len() == 2
            && cube.uv.contains_key("north")
            && cube.uv.contains_key("south")
        {
            2
        } else if cube.uv.len() == 2 && cube.uv.contains_key("east") && cube.uv.contains_key("west")
        {
            0
        } else {
            anyhow::bail!("impostor cards need front and back textures on their thin axis");
        };
        ensure!(
            cube.size[axis] <= 0.25
                && cube.size[2 - axis] > cube.size[axis]
                && cube.size[1] > cube.size[axis],
            "impostor card must be thin"
        );
        ensure!(
            axes.insert(axis),
            "impostor cards must cross on different axes"
        );
    }
    Ok(())
}
