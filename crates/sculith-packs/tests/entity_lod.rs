use anyhow::{Context, Result};
use sculith_packs::bundle::{Archive, PackSource};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Cursor, Read},
    path::Path,
};
use tempfile::TempDir;
use zip::ZipArchive;

fn write_json(root: &Path, name: &str, document: &Value) -> Result<()> {
    let path = root.join(name);
    fs::create_dir_all(path.parent().context("asset parent")?)?;
    fs::write(path, serde_json::to_vec(document)?)?;
    Ok(())
}

fn member(pack: &Archive, name: &str) -> Result<Vec<u8>> {
    let mut zip = ZipArchive::new(Cursor::new(&pack.bytes[..]))?;
    let mut bytes = Vec::new();
    zip.by_name(name)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn fixture() -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("manifest.json"),
        include_bytes!("fixtures/pack/manifest.json"),
    )?;
    let full: Value = serde_json::from_slice(include_bytes!(
        "fixtures/pack/models/entity/sculith_statue.geo.json"
    ))?;
    write_json(root, "models/entity/test.geo.json", &full)?;
    let mut simple = full;
    let row = &mut simple["minecraft:geometry"][0];
    row["description"]["identifier"] = json!("geometry.sculith.statue.simplified");
    row["bones"]
        .as_array_mut()
        .context("full model fixture bones")?
        .truncate(2);
    write_json(root, "models/entity/test_simplified.geo.json", &simple)?;

    let far = json!({"format_version": "1.12.0", "minecraft:geometry": [{
        "description": {"identifier": "geometry.sculith.statue.impostor", "texture_width":4,"texture_height":1},
        "bones": [{"name":"root","cubes":[
            {"origin":[-8,0,0],"size":[16,16,0.015625],"uv":{
                "north":{"uv":[0,0],"uv_size":[1,1]}, "south":{"uv":[1,0],"uv_size":[1,1]}
            }},
            {"origin":[0,0,-8],"size":[0.015625,16,16],"uv":{
                "east":{"uv":[2,0],"uv_size":[1,1]}, "west":{"uv":[3,0],"uv_size":[1,1]}
            }}
        ]}]
    }]});
    write_json(root, "models/entity/test_impostor.geo.json", &far)?;
    fs::create_dir_all(root.join("textures/entity"))?;
    fs::write(
        root.join("textures/entity/test.png"),
        include_bytes!("fixtures/pack/textures/entity/sculith_statue.png"),
    )?;
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 4, 1);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()?
        .write_image_data(&[0, 0, 0, 0, 255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255])?;
    fs::write(root.join("textures/entity/test_impostor.png"), png)?;

    write_json(
        root,
        "entity/test.entity.json",
        &json!({
            "format_version":"1.10.0",
            "minecraft:client_entity":{"description":{
                "identifier":"sculith:test_lod","runtime_identifier":"minecraft:armor_stand",
                "materials":{"default":"entity_alphatest"},
                "textures":{"full":"textures/entity/test","impostor":"textures/entity/test_impostor"},
                "geometry":{"full":"geometry.sculith.statue","simplified":"geometry.sculith.statue.simplified","impostor":"geometry.sculith.statue.impostor"},
                "render_controllers":["controller.render.sculith_lod"]
            }}
        }),
    )?;
    write_json(
        root,
        "render_controllers/test.render_controllers.json",
        &json!({
            "format_version":"1.8.0",
            "render_controllers":{"controller.render.sculith_lod":{
                "arrays":{
                    "geometries":{"Array.sculith_lod_geometries":["Geometry.full","Geometry.simplified","Geometry.impostor"]},
                    "textures":{"Array.sculith_lod_textures":["Texture.full","Texture.impostor"]}
                },
                "geometry":"Array.sculith_lod_geometries[(query.distance_from_camera / (16.0 * math.max(1.0, query.client_max_render_distance))) < 0.25 ? 0 : ((query.distance_from_camera / (16.0 * math.max(1.0, query.client_max_render_distance))) < 0.5 ? 1 : 2)]",
                "materials":[{"*":"Material.default"}],
                "textures":["Array.sculith_lod_textures[(query.distance_from_camera / (16.0 * math.max(1.0, query.client_max_render_distance))) < 0.5 ? 0 : 1]"]
            }}
        }),
    )?;
    write_json(
        root,
        "model-mapping.json",
        &json!({
            "models":[{
                "bedrock":"sculith:test_lod", "java":"sculith:test_lod", "entity":"entity/test.entity.json",
                "geometry":"models/entity/test.geo.json", "texture":"textures/entity/test.png",
                "controller":"render_controllers/test.render_controllers.json",
                "lod":{
                    "simplified_geometry":"models/entity/test_simplified.geo.json",
                    "impostor_geometry":"models/entity/test_impostor.geo.json",
                    "impostor_texture":"textures/entity/test_impostor.png"
                }
            }]
        }),
    )?;
    Ok(dir)
}

#[test]
fn bundles_all_bedrock_tiers_and_only_full_geometry_for_java() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    let bundle = PackSource::read(root, &root.join("model-mapping.json"))?.compile()?;
    let [model] = bundle.report.converted_models.as_slice() else {
        anyhow::bail!("expected one tracked model mapping");
    };
    assert_eq!(model.bedrock, "sculith:test_lod");
    let lod = model.lod.as_ref().context("missing render tiers")?;
    for name in [
        &model.entity,
        &model.geometry,
        &model.controller,
        &lod.simplified_geometry,
        &lod.impostor_geometry,
        &lod.impostor_texture,
    ] {
        assert_eq!(
            member(&bundle.bedrock, name)?,
            fs::read(root.join(name))?,
            "{name}"
        );
    }

    let java: Value = serde_json::from_slice(&member(
        &bundle.java,
        "assets/sculith/models/sculith/test_lod.json",
    )?)?;
    assert_eq!(
        java["elements"]
            .as_array()
            .context("full Java model")?
            .len(),
        3
    );
    assert!(
        member(
            &bundle.java,
            "assets/sculith/textures/item/sculith_models/test_lod_impostor.png"
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn rejects_identical_detail_and_thick_impostor() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    let mapping = root.join("model-mapping.json");
    let simple = root.join("models/entity/test_simplified.geo.json");
    let original = fs::read(&simple)?;
    let mut same: Value =
        serde_json::from_slice(&fs::read(root.join("models/entity/test.geo.json"))?)?;
    same["minecraft:geometry"][0]["description"]["identifier"] =
        json!("geometry.sculith.statue.simplified");
    fs::write(&simple, serde_json::to_vec(&same)?)?;
    let failed = PackSource::read(root, &mapping)?
        .compile()
        .err()
        .context("unreduced model accepted")?;
    assert!(format!("{failed:#}").contains("fewer cuboids and faces"));
    fs::write(simple, original)?;

    let impostor = root.join("models/entity/test_impostor.geo.json");
    let mut thick: Value = serde_json::from_slice(&fs::read(&impostor)?)?;
    thick["minecraft:geometry"][0]["bones"][0]["cubes"][0]["size"][2] = json!(2);
    fs::write(impostor, serde_json::to_vec(&thick)?)?;
    let failed = PackSource::read(root, &mapping)?
        .compile()
        .err()
        .context("non-card impostor accepted")?;
    assert!(format!("{failed:#}").contains("impostor card must be thin"));
    Ok(())
}

#[test]
fn refuses_dynamic_lod_below_the_molang_engine_version() -> Result<()> {
    let dir = fixture()?;
    let root = dir.path();
    let mut manifest: Value = serde_json::from_slice(&fs::read(root.join("manifest.json"))?)?;
    manifest["header"]["min_engine_version"] = json!([1, 21, 49]);
    write_json(root, "manifest.json", &manifest)?;
    let error = PackSource::read(root, &root.join("model-mapping.json"))?
        .compile()
        .err()
        .context("invalid experiment unexpectedly compiled")?;
    assert!(format!("{error:#}").contains("min_engine_version >= [1, 21, 50]"));
    manifest["header"]["min_engine_version"] = json!([1, 21, 50]);
    write_json(root, "manifest.json", &manifest)?;
    PackSource::read(root, &root.join("model-mapping.json"))?.compile()?;
    Ok(())
}

#[test]
fn terrain_faces_and_time_of_day_survive_native_and_java_delivery() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/distant-terrain");
    let source = PackSource::read(&root.join("pack"), &root.join("mapping.json"))?;
    let bundle = source.compile()?;
    assert_eq!(bundle.report.converted_models.len(), 6);
    let controller = "render_controllers/sculith_terrain.render_controllers.json";
    let mut document: Value = serde_json::from_slice(&member(&bundle.bedrock, controller)?)?;
    let brightness = &mut document["render_controllers"]["controller.render.sculith_terrain"]["light_color_multiplier"];
    assert_eq!(
        brightness,
        "math.clamp(4.5 - 16.0 * math.abs(query.time_of_day - 0.5), 0.22, 1.0)"
    );

    for tile in &bundle.report.converted_models {
        let atlas = member(&bundle.bedrock, &tile.texture)?;
        let mut decoder = png::Decoder::new(Cursor::new(&atlas)).read_info()?;
        let mut pixels = vec![
            0;
            decoder
                .output_buffer_size()
                .context("missing texture size")?
        ];
        let info = decoder.next_frame(&mut pixels)?;
        assert_eq!(
            (info.width, info.height, info.color_type),
            (64, 128, png::ColorType::Rgb)
        );
        let top = &pixels[16 * 64 * 3..80 * 64 * 3];
        let (colors, _) = top.as_chunks::<3>();
        assert!(colors.iter().any(|pixel| pixel != &colors[0]));
        let name = tile.java.strip_prefix("sculith:").context("tile ID")?;
        let java: Value = serde_json::from_slice(&member(
            &bundle.java,
            &format!("assets/sculith/models/sculith/{name}.json"),
        )?)?;
        let mesh = &java["elements"][0];
        assert_eq!(mesh["faces"]["up"]["uv"], json!([0.0, 2.0, 16.0, 10.0]));
        assert_eq!(mesh["faces"]["north"]["uv"], json!([0.0, 12.0, 16.0, 14.0]));
        assert_eq!(
            member(
                &bundle.java,
                &format!("assets/sculith/textures/item/sculith_models/{name}.png")
            )?,
            atlas
        );
    }
    *brightness = json!("query.other_expression");
    let changed = source.with_edits(vec![sculith_packs::bundle::PackEdit::Put {
        path: controller.to_owned(),
        bytes: serde_json::to_vec(&document)?,
    }])?;
    assert!(changed.compile().is_err());
    Ok(())
}
