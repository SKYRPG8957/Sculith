use aes::{Aes256, cipher::KeyIvInit};
use anyhow::{Context, Result, ensure};
use sculith_packs::{
    bundle::{Archive, PackEdit, PackSource},
    protection::BedrockEncryption,
};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::{
    fs,
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

fn fixture() -> Result<(TempDir, PathBuf)> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("source");
    fs::create_dir_all(root.join("textures/blocks"))?;
    fs::create_dir(root.join("animations"))?;
    fs::write(
        root.join("manifest.json"),
        include_bytes!("fixtures/pack/manifest.json"),
    )?;
    let mut image = Vec::new();
    let mut encoder = png::Encoder::new(&mut image, 2, 4);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&[0x78; 32])?;
    fs::write(root.join("textures/blocks/grass_top.png"), image)?;
    fs::write(
        root.join("textures/flipbook_textures.json"),
        serde_json::to_vec(&json!([{
            "flipbook_texture": "textures/blocks/grass_top", "atlas_tile": "grass_top",
            "frames": [1, 0, 1], "ticks_per_frame": 3, "blend_frames": true
        }]))?,
    )?;
    fs::write(
        root.join("animations/player.animation.json"),
        serde_json::to_vec(&json!({
            "animations": {
                "animation.player.walk": {
                    "loop": true, "animation_length": 1,
                    "bones": {"right_arm": {"rotation": {"1": [90, 0, 0], "0.0": [0, 0, 0]}}}
                },
                "animation.player.idle": {"bones": {"body": {"rotation": ["q.life_time", 0, 0]}}},
                "animation.sculith.wave": {"loop": "hold_on_last_frame",
                    "bones": {"head": {"scale": 1.25, "position": [2, 3, 4]}}}
            }
        }))?,
    )?;
    Ok((dir, root))
}

fn source(root: &Path) -> Result<PackSource> {
    PackSource::read(root, Path::new(""))
}

fn member(pack: &Archive, path: &str) -> Result<Vec<u8>> {
    let mut zip = ZipArchive::new(Cursor::new(&pack.bytes[..]))?;
    let mut data = Vec::new();
    zip.by_name(path)?.read_to_end(&mut data)?;
    Ok(data)
}

fn decrypt(key: &str, bytes: &mut [u8]) -> Result<()> {
    ensure!(key.is_ascii() && key.len() == 32, "invalid content key");
    let mut cipher =
        cfb8::Decryptor::<Aes256>::new_from_slices(key.as_bytes(), &key.as_bytes()[..16])
            .ok()
            .context("invalid cipher")?;
    cipher.decrypt(bytes);
    Ok(())
}

#[test]
fn encrypted_bedrock_revision_round_trips_without_changing_source() -> Result<()> {
    let (dir, root) = fixture()?;
    let key_path = dir.path().join("keys/bedrock-pack.key");
    let key = BedrockEncryption::open_or_create(&key_path)?;
    let input = source(&root)?;
    let pack = input.compile_for_delivery(Some(&key))?;
    let clear = input.compile()?;
    assert!(clear.bedrock_content_key().is_empty());
    assert_ne!(pack.bedrock_id, clear.bedrock_id);
    assert_eq!(
        pack.bedrock.sha256,
        <[u8; 32]>::from(Sha256::digest(&pack.bedrock.bytes))
    );
    assert!(pack.write(&dir.path().join("export")).is_err());
    let mut contents = member(&pack.bedrock, "contents.json")?;
    ensure!(contents.len() > 256);
    assert_eq!(&contents[..8], &[0, 0, 0, 0, 0xfc, 0xb9, 0xcf, 0x9b]);
    assert_eq!(contents[16], 36);
    assert_eq!(&contents[17..53], pack.bedrock_id.to_string().as_bytes());
    decrypt(pack.bedrock_content_key(), &mut contents[256..])?;
    let index: Value = serde_json::from_slice(&contents[256..])?;
    assert_eq!(index["version"], 1);
    let mut count = 0;
    for entry in index["content"].as_array().context("content list")? {
        let path = entry["path"].as_str().context("entry path")?;
        let mut bytes = member(&pack.bedrock, path)?;
        if path == "manifest.json" {
            assert!(entry.get("key").is_none());
            let manifest: Value = serde_json::from_slice(&bytes)?;
            assert_eq!(manifest["header"]["uuid"], pack.bedrock_id.to_string());
        } else {
            let original = fs::read(root.join(path))?;
            assert_ne!(bytes, original);
            decrypt(
                entry["key"].as_str().context("missing member key")?,
                &mut bytes,
            )?;
            assert_eq!(bytes, original);
            count += 1;
        }
    }
    assert_eq!(count, 3);
    let installation_key = fs::read(&key_path)?;
    for archive in [&pack.bedrock, &pack.java] {
        assert!(
            !archive
                .bytes
                .windows(32)
                .any(|w| w == installation_key || w == pack.bedrock_content_key().as_bytes())
        );
    }
    assert!(!root.join("contents.json").exists());
    let reopened = BedrockEncryption::open_or_create(&key_path)?;
    let again = source(&root)?.compile_for_delivery(Some(&reopened))?;
    assert_eq!(pack.bedrock_id, again.bedrock_id);
    assert_eq!(pack.bedrock.bytes, again.bedrock.bytes);
    let edit = input.with_edits(vec![PackEdit::Put {
        path: "new.txt".into(),
        bytes: b"revision".to_vec(),
    }])?;
    let changed = edit.compile_for_delivery(Some(&reopened))?;
    assert_ne!(pack.bedrock_id, changed.bedrock_id);
    ensure!(
        pack.bedrock_content_key() != changed.bedrock_content_key(),
        "content key did not rotate"
    );
    let other = BedrockEncryption::open_or_create(&dir.path().join("other.key"))?;
    let different = input.compile_for_delivery(Some(&other))?;
    assert_ne!(pack.bedrock_id, different.bedrock_id);
    Ok(())
}

#[test]
fn encryption_rejects_reserved_index_and_invalid_key() -> Result<()> {
    let (dir, root) = fixture()?;
    let path = dir.path().join("pack.key");
    let key = BedrockEncryption::open_or_create(&path)?;
    fs::write(root.join("Contents.json"), "{}")?;
    assert!(source(&root)?.compile_for_delivery(Some(&key)).is_err());
    fs::write(&path, [5; 12])?;
    assert!(BedrockEncryption::open_or_create(&path).is_err());
    assert_eq!(fs::read(path)?, [5; 12]);
    Ok(())
}

#[test]
fn automatic_migration_produces_native_flipbooks_and_numeric_player_tracks() -> Result<()> {
    let (_dir, root) = fixture()?;
    let bundle = source(&root)?.compile()?;
    let pack = &bundle.java;
    let meta: Value = serde_json::from_slice(&member(pack, "pack.mcmeta")?)?;
    assert_eq!(meta["pack"]["min_format"], json!([97, 1]));
    assert_eq!(meta["pack"]["max_format"], json!([104, 0]));
    let png = "assets/minecraft/textures/block/grass_block_top.png";
    assert_eq!(
        member(pack, png)?,
        fs::read(root.join("textures/blocks/grass_top.png"))?
    );
    let animation: Value = serde_json::from_slice(&member(pack, &format!("{png}.mcmeta"))?)?;
    assert_eq!(
        animation["animation"],
        json!({"frames": [1, 0, 1], "frametime": 3, "interpolate": true})
    );
    let player: Value =
        serde_json::from_slice(&member(pack, "assets/sculith/player_animations.json")?)?;
    let clip = &player["clips"][0];
    assert_eq!(clip["condition"], "moving");
    assert_eq!(clip["playback"], "loop");
    assert_eq!(clip["channels"][0]["bone"], "rightArm");
    assert_eq!(
        clip["channels"][0]["keys"],
        json!([[0.0, 0.0, 0.0, 0.0], [1.0, 90.0, 0.0, 0.0]])
    );
    assert_eq!(
        bundle.report.animations.player_clips,
        ["animation.player.walk"]
    );
    assert_eq!(bundle.report.animations.skipped.len(), 1);
    assert!(!player.to_string().contains("life_time"));
    Ok(())
}

#[test]
fn authored_bindings_win_and_invalid_tracks_stay_on_bedrock() -> Result<()> {
    let (_dir, root) = fixture()?;
    fs::create_dir(root.join("entity"))?;
    fs::write(
        root.join("entity/player.entity.json"),
        serde_json::to_vec(&json!({
            "minecraft:client_entity": {"description": {
                "identifier": "minecraft:player",
                "animations": {"wave":"animation.sculith.wave","walk":"animation.player.walk"},
                "scripts": {"animate":[{"wave": "q.is_sneaking"},{"walk":"q.life_time > 2"}]}
            }}
        }))?,
    )?;
    fs::write(
        root.join("textures/flipbook_textures.json"),
        br#"[{"flipbook_texture":"textures/blocks/grass_top","frames":[2]}]"#,
    )?;
    let bundle = source(&root)?.compile()?;
    assert_eq!(bundle.report.animations.skipped.len(), 2);
    assert!(bundle.report.animations.flipbooks.is_empty());
    let player: Value = serde_json::from_slice(&member(
        &bundle.java,
        "assets/sculith/player_animations.json",
    )?)?;
    assert_eq!(player["clips"][0]["condition"], "crouching");
    assert_eq!(player["clips"][0]["playback"], "hold");
    assert_eq!(
        player["clips"][0]["channels"][1]["keys"][0],
        json!([0.0, 1.25, 1.25, 1.25])
    );
    assert_eq!(
        bundle.report.animations.player_clips,
        ["animation.sculith.wave"]
    );
    assert!(member(&bundle.bedrock, "entity/player.entity.json").is_ok());
    Ok(())
}

fn java_zip(name: &str, metadata: &[u8]) -> Result<Vec<u8>> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(name, SimpleFileOptions::default())?;
    zip.write_all(metadata)?;
    Ok(zip.finish()?.into_inner())
}

#[test]
fn explicit_java_zip_is_frozen_and_independent_of_bedrock_encryption() -> Result<()> {
    let (dir, root) = fixture()?;
    let path = dir.path().join("java.zip");
    let original = java_zip(
        "pack.mcmeta",
        br#"{"pack":{"description":"Separate","min_format":[97,1],"max_format":[104,0]}}"#,
    )?;
    fs::write(&path, &original)?;
    let input = source(&root)?.with_java_pack(&path)?;
    let key = BedrockEncryption::open_or_create(&dir.path().join("pack.key"))?;
    fs::write(&path, b"replaced after snapshot")?;
    let bundle = input.compile_for_delivery(Some(&key))?;
    assert_eq!(&bundle.java.bytes[..], &original);
    assert_eq!(bundle.java.sha1, hex::encode(Sha1::digest(&original)));
    assert!(bundle.report.java_override && bundle.report.animations.player_clips.is_empty());
    assert!(!bundle.bedrock_content_key().is_empty());
    assert!(source(&root)?.with_java_pack(&path).is_err());
    for (name, body) in [
        ("nested/pack.mcmeta", "{}"),
        ("pack.mcmeta", "invalid"),
        ("pack.mcmeta", r#"{"pack":{}}"#),
        (
            "pack.mcmeta",
            r#"{"pack":{"description":"broken","pack_format":null}}"#,
        ),
        (
            "pack.mcmeta",
            r#"{"pack":{"description":"broken","min_format":[104,0],"max_format":[97,1]}}"#,
        ),
        (
            "pack.mcmeta",
            r#"{"pack":{"description":"broken","min_format":0,"max_format":104}}"#,
        ),
    ] {
        fs::write(&path, java_zip(name, body.as_bytes())?)?;
        assert!(source(&root)?.with_java_pack(&path).is_err());
    }
    Ok(())
}

#[test]
fn player_controller_only_flattens_reversible_transitions() -> Result<()> {
    let (_dir, root) = fixture()?;
    fs::create_dir(root.join("entity"))?;
    fs::create_dir(root.join("animation_controllers"))?;
    fs::write(
        root.join("entity/player.entity.json"),
        serde_json::to_vec(&json!({
            "minecraft:client_entity": {"description": {
                "identifier":"minecraft:player",
                "animations":{"main":"controller.animation.test","stand":"animation.sculith.wave","stride":"animation.player.walk"},
                "scripts":{"animate":["main"]}
            }}
        }))?,
    )?;
    let path = root.join("animation_controllers/player.controller.json");
    let mut control = json!({"animation_controllers":{"controller.animation.test":{"states":{
        "default":{"animations":["stand"],"transitions":[{"walk":"query.ground_speed > 0.0"}]},
        "walk":{"animations":["stride"],"transitions":[{"default":"q.ground_speed == 0.0"}]}
    }}}});
    fs::write(&path, serde_json::to_vec(&control)?)?;
    let bundle = source(&root)?.compile()?;
    let data: Value = serde_json::from_slice(&member(
        &bundle.java,
        "assets/sculith/player_animations.json",
    )?)?;
    assert_eq!(data["clips"][0]["id"], "animation.sculith.wave");
    assert_eq!(data["clips"][0]["condition"], "idle");
    assert_eq!(data["clips"][1]["id"], "animation.player.walk");
    assert_eq!(data["clips"][1]["condition"], "moving");
    assert!(bundle.report.animations.skipped.is_empty());
    control["animation_controllers"]["controller.animation.test"]["states"]["walk"]["transitions"]
        [0]["default"] = json!("q.is_sneaking");
    fs::write(&path, serde_json::to_vec(&control)?)?;
    let unsupported = source(&root)?.compile()?;
    assert!(unsupported.report.animations.player_clips.is_empty());
    assert_eq!(unsupported.report.animations.skipped.len(), 1);
    assert_eq!(
        member(
            &unsupported.bedrock,
            "animation_controllers/player.controller.json"
        )?,
        fs::read(path)?
    );
    Ok(())
}

#[test]
fn automatic_migration_is_identical_for_a_directory_and_mcpack() -> Result<()> {
    let (dir, root) = fixture()?;
    let input = dir.path().join("source.mcpack");
    let mut packed = ZipWriter::new(fs::File::create(&input)?);
    for name in [
        "manifest.json",
        "textures/blocks/grass_top.png",
        "textures/flipbook_textures.json",
        "animations/player.animation.json",
    ] {
        packed.start_file(name, SimpleFileOptions::default())?;
        packed.write_all(&fs::read(root.join(name))?)?;
    }
    packed.finish()?;
    let expected = source(&root)?.compile()?;
    let actual = source(&input)?.compile()?;
    assert_eq!(actual.java.sha256, expected.java.sha256);
    assert_eq!(actual.bedrock.sha256, expected.bedrock.sha256);
    Ok(())
}

#[test]
fn player_controllers_keep_reused_actions_and_simple_outer_conditions() -> Result<()> {
    let (_dir, root) = fixture()?;
    fs::create_dir(root.join("entity"))?;
    fs::create_dir(root.join("animation_controllers"))?;
    fs::write(
        root.join("entity/player.entity.json"),
        serde_json::to_vec(&json!({
            "minecraft:client_entity":{"description":{
                "identifier":"minecraft:player",
                "animations":{"stance":"controller.animation.stance","pose":"controller.animation.pose",
                    "arm":"animation.player.walk","face":"animation.sculith.wave"},
                "scripts":{"animate":["stance",{"pose":"Q.IS_SNEAKING == 1.0;"},{"face":"q.is_swimming && q.is_sprinting"}]}
            }}
        }))?,
    )?;
    fs::write(
        root.join("animation_controllers/poses.json"),
        serde_json::to_vec(&json!({
            "animation_controllers":{
                "controller.animation.stance":{"states":{
                    "default":{"animations":["arm"],"transitions":[{"jump":"q.is_on_ground == 0"}]},
                    "jump":{"animations":["face","arm"],"transitions":[{"default":"query.is_on_ground == true"}]}
                }},
                "controller.animation.pose":{"states":{"default":{"animations":["face"]}}}
            }
        }))?,
    )?;
    let bundle = source(&root)?.compile()?;
    let data: Value = serde_json::from_slice(&member(
        &bundle.java,
        "assets/sculith/player_animations.json",
    )?)?;
    let clips = data["clips"].as_array().context("missing exported clips")?;
    let actions: Vec<_> = clips
        .iter()
        .map(|clip| (&clip["id"], &clip["condition"]))
        .collect();
    assert_eq!(
        serde_json::to_value(actions)?,
        json!([
            ["animation.player.walk", "grounded"],
            ["animation.sculith.wave", "airborne"],
            ["animation.player.walk", "airborne"],
            ["animation.sculith.wave", "crouching"]
        ])
    );
    assert!(bundle.report.animations.skipped.is_empty());
    let gated = &data["guarded"][0];
    assert_eq!(gated["at"], 4);
    assert_eq!(gated["require"], json!(["swimming", "sprinting"]));
    assert_eq!(gated["exclude"], json!([]));
    assert_eq!(gated["id"], "animation.sculith.wave");
    Ok(())
}

#[test]
fn guarded_layers_preserve_order_and_skip_unhandled_conditions_entirely() -> Result<()> {
    let (_dir, root) = fixture()?;
    fs::create_dir(root.join("entity"))?;
    fs::create_dir(root.join("animation_controllers"))?;
    fs::write(
        root.join("entity/player.entity.json"),
        serde_json::to_vec(&json!({"minecraft:client_entity":{"description":{
            "identifier":"minecraft:player",
            "animations":{"pose":"controller.animation.pose",
                 "walk":"animation.player.walk","wave":"animation.sculith.wave"},
            "scripts":{"animate":[
                {"walk":"(q.ground_speed > 0.0) && !(q.is_sprinting == 1)"},
                {"wave":"q.is_sneaking"},
                {"pose":"q.is_on_ground"},
                {"wave":"q.is_moving == false"},
                {"walk":"!query.is_riding"},
                {"walk":"q.is_sprinting && q.life_time > 2"},
                {"walk":"q.is_sprinting || q.is_swimming"},
                {"walk":"q.is_on_ground && !q.is_on_ground"},
                {"walk":"q.is_moving &&"},
                {"walk":"q.is_moving && q.is_moving == 1"}
            ]}
        }}}))?,
    )?;
    fs::write(
        root.join("animation_controllers/poses.json"),
        serde_json::to_vec(&json!({"animation_controllers":{
            "controller.animation.pose":{"states":{"default":{"animations":[
                {"wave":"!(query.is_using_item == 0 || query.is_sneaking)"}
            ]}}}
        }}))?,
    )?;
    let bundle = source(&root)?.compile()?;
    let data: Value = serde_json::from_slice(&member(
        &bundle.java,
        "assets/sculith/player_animations.json",
    )?)?;
    let plain = data["clips"].as_array().context("plain clips missing")?;
    let conditions: Vec<_> = plain.iter().map(|clip| &clip["condition"]).collect();
    assert_eq!(conditions, vec!["crouching", "idle", "moving"]);
    let guarded = data["guarded"]
        .as_array()
        .context("guarded clips missing")?;
    assert_eq!(guarded.len(), 3);
    for (gate, at, require, exclude) in [
        (&guarded[0], 0, json!(["moving"]), json!(["sprinting"])),
        (
            &guarded[1],
            2,
            json!(["grounded", "using"]),
            json!(["crouching"]),
        ),
        (&guarded[2], 4, json!([]), json!(["riding"])),
    ] {
        assert_eq!(gate["at"], at);
        assert_eq!(gate["require"], require);
        assert_eq!(gate["exclude"], exclude);
        assert!(gate.get("condition").is_none());
    }
    assert_eq!(bundle.report.animations.player_clips.len(), 6);
    assert_eq!(bundle.report.animations.skipped.len(), 4);
    Ok(())
}

#[test]
fn player_layers_follow_the_script_even_when_ids_or_files_sort_differently() -> Result<()> {
    let (_dir, root) = fixture()?;
    fs::create_dir(root.join("entity"))?;
    fs::write(
        root.join("entity/player.entity.json"),
        serde_json::to_vec(&json!({
            "minecraft:client_entity": {"description": {
                "identifier": "minecraft:player",
                "animations": {
                    "first": "animation.z.base",
                    "last": "animation.a.overwrite",
                    "also": "animation.z.base"
                },
                "scripts": {"animate": [
                    {"first":"query.is_moving"}, "last", {"also":"query.is_swimming"}
                ]}
            }}
        }))?,
    )?;
    for (name, id, angle, replace) in [
        ("a", "animation.a.overwrite", 75, true),
        ("z", "animation.z.base", 15, false),
    ] {
        fs::write(
            root.join(format!("animations/{name}.json")),
            serde_json::to_vec(&json!({"animations": { (id): {
                "loop": true, "override_previous_animation": replace,
                "bones": {"rightarm": {"rotation": [angle, 0, 0]}}
            }}}))?,
        )?;
    }
    let bundle = source(&root)?.compile()?;
    let data: Value = serde_json::from_slice(&member(
        &bundle.java,
        "assets/sculith/player_animations.json",
    )?)?;
    let tracks = data["clips"].as_array().context("player clip sequence")?;
    assert_eq!(tracks.len(), 3);
    assert_eq!(tracks[0]["condition"], "moving");
    assert_eq!(tracks[1]["condition"], "always");
    assert_eq!(tracks[1]["replace"], true);
    assert_eq!(tracks[2]["condition"], "swimming");
    assert_eq!(
        bundle.report.animations.player_clips,
        [
            "animation.z.base",
            "animation.a.overwrite",
            "animation.z.base"
        ]
    );
    Ok(())
}

#[test]
fn player_tracks_accept_numeric_literals_but_never_run_expressions() -> Result<()> {
    let (_dir, root) = fixture()?;
    let source_file = root.join("animations/player.animation.json");
    let animation = serde_json::to_vec(&json!({"animations": {
        "animation.player.walk": {
            "loop": true, "animation_length": "0.5",
            "bones": {"left_arm": {
                "rotation": {"0": [0, " 1.25 ", 0], "0.5": ["-2.5e1", 0, "0"]},
                "scale": {"0": {"post": "1.25"}, "0.5": "1"}
            }}
        },
        "animation.player.idle": {"bones": {"body": {"rotation": ["q.life_time", 0, 0]}}},
        "animation.player.attack": {"bones": {"head": {"scale": "NaN"}}},
        "animation.player.glide": {"bones": {"head": {"scale": "1e99"}}},
        "animation.player.swim": {"bones": {"head": {"scale": "18"}}}
    }}))?;
    fs::write(&source_file, &animation)?;
    let bundle = source(&root)?.compile()?;
    assert_eq!(
        bundle.report.animations.player_clips,
        ["animation.player.walk"]
    );
    assert_eq!(bundle.report.animations.skipped.len(), 4);
    let data: Value = serde_json::from_slice(&member(
        &bundle.java,
        "assets/sculith/player_animations.json",
    )?)?;
    let channels = &data["clips"][0]["channels"];
    assert_eq!(
        channels[0]["keys"],
        json!([[0.0, 0.0, 1.25, 0.0], [0.5, -25.0, 0.0, 0.0]])
    );
    assert_eq!(channels[1]["keys"][0], json!([0.0, 1.25, 1.25, 1.25]));
    assert_eq!(
        member(&bundle.bedrock, "animations/player.animation.json")?,
        animation
    );
    assert_eq!(fs::read(&source_file)?, animation);
    Ok(())
}

#[test]
fn player_steps_apply_at_the_key_without_changing_the_companion_format() -> Result<()> {
    let (_dir, root) = fixture()?;
    let src = serde_json::to_vec(&json!({"animations": {
        "animation.player.walk": {
            "loop": true, "blend_weight": "1.0", "loop_delay": 0, "start_delay": "0",
            "bones": {"head": {
                "rotation": {"0":0, "0.5":{"pre":[15],"post":[30,0,0]}, "1":[0]},
                "position": "-1.5",
                "scale": {"0.5":{"pre":"1","post":[2],"lerp_mode":"linear"}, "1":1}
            }}
        },
        "animation.player.idle": {"bones":{"body":{"position":{"0":{"pre":"q.foo","post":2}}}}},
        "animation.player.attack": {"bones":{"head":{"rotation":[1,2]}}},
        "animation.player.swim": {"blend_weight":0.5,"bones":{"head":{"rotation":[1]}}},
        "animation.player.glide": {"bones":{"head":{"scale":{"0":1,"0.0":2}}}},
        "animation.player.ride": {"bones":{"head":{"rotation":{"1":{"post":[1],"lerp_mode":"bezier"}}}}}
    }}))?;
    fs::write(root.join("animations/player.animation.json"), &src)?;
    let bundle = source(&root)?.compile()?;
    assert_eq!(
        bundle.report.animations.player_clips,
        ["animation.player.walk"]
    );
    assert_eq!(bundle.report.animations.skipped.len(), 5);
    let player: Value = serde_json::from_slice(&member(
        &bundle.java,
        "assets/sculith/player_animations.json",
    )?)?;
    assert_eq!(player["version"], 1);
    let channels = &player["clips"][0]["channels"];
    let rotation: Vec<[f32; 4]> = serde_json::from_value(channels[0]["keys"].clone())?;
    assert_eq!(
        rotation,
        [
            [0.0, 0.0, 0.0, 0.0],
            [0.5f32.next_down(), 15.0, 15.0, 15.0],
            [0.5, 30.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0]
        ]
    );
    assert!(channels[0].get("catmullrom").is_none());
    assert_eq!(channels[1]["keys"], json!([[0.0, -1.5, -1.5, -1.5]]));
    let scales: Vec<[f32; 4]> = serde_json::from_value(channels[2]["keys"].clone())?;
    assert_eq!(
        scales,
        [
            [0.5f32.next_down(), 1.0, 1.0, 1.0],
            [0.5, 2.0, 2.0, 2.0],
            [1.0, 1.0, 1.0, 1.0]
        ]
    );
    assert_eq!(
        member(&bundle.bedrock, "animations/player.animation.json")?,
        src
    );
    Ok(())
}

#[test]
fn alternate_player_file_drives_animation_selection_by_identifier() -> Result<()> {
    let (_dir, root) = fixture()?;
    fs::create_dir_all(root.join("entity/custom"))?;
    let path = "entity/custom/avatar.json";
    let source_json = br#"{"minecraft:client_entity":{"description":{
        "identifier":"minecraft:player",
        "animations":{"wave":"animation.sculith.wave"},
        "scripts":{"animate":[{"wave":"query.is_using_item"}]}
    }}}"#;
    fs::write(root.join(path), source_json)?;
    fs::write(
        root.join("entity/cow.entity.json"),
        br#"{"minecraft:client_entity":{"description":{"identifier":"minecraft:cow"}}}"#,
    )?;
    let bundle = source(&root)?.compile()?;
    assert_eq!(
        bundle.report.animations.player_clips,
        ["animation.sculith.wave"]
    );
    let player: Value = serde_json::from_slice(&member(
        &bundle.java,
        "assets/sculith/player_animations.json",
    )?)?;
    assert_eq!(player["clips"][0]["condition"], "using");
    assert_eq!(member(&bundle.bedrock, path)?, source_json);
    fs::write(root.join("entity/second.json"), source_json)?;
    let duplicate = source(&root)?.compile()?;
    assert!(duplicate.report.animations.player_clips.is_empty());
    assert!(
        duplicate
            .report
            .animations
            .skipped
            .iter()
            .any(|s| s.contains("multiple player"))
    );
    Ok(())
}

#[test]
fn pack_comments_are_ignored_only_outside_strings_in_bedrock_documents() -> Result<()> {
    let (_dir, root) = fixture()?;
    fs::create_dir(root.join("entity"))?;
    let entity = br#"{
        // exported locally
        "minecraft:client_entity": {
            "description": {
                "identifier": "minecraft:player", /* ignore " } { */
                "animations":{"wave":"animation.sculith.wave"},
                "scripts":{"animate":[{"wave":"q.is_on_ground"}]},
                "note":"https://sculith.invalid/\"/* // must remain */" // last
            }
        }
    }"#;
    fs::write(root.join("entity/player.entity.json"), entity)?;
    for path in [
        "manifest.json",
        "animations/player.animation.json",
        "textures/flipbook_textures.json",
    ] {
        let path = root.join(path);
        let mut data = b"\xef\xbb\xbf/* multi\nline */\r\n".to_vec();
        data.extend(fs::read(&path)?);
        data.extend(b"// exported");
        fs::write(path, data)?;
    }
    let bundle = source(&root)?.compile()?;
    assert_eq!(
        bundle.report.animations.player_clips,
        ["animation.sculith.wave"]
    );
    assert_eq!(bundle.report.animations.flipbooks.len(), 1);
    assert_eq!(
        member(&bundle.bedrock, "entity/player.entity.json")?,
        entity
    );
    assert_eq!(
        member(&bundle.bedrock, "animations/player.animation.json")?,
        fs::read(root.join("animations/player.animation.json"))?
    );
    fs::write(root.join("mapping.json"), b"{/* only bedrock */}")?;
    assert!(source(&root).is_err());
    Ok(())
}

#[test]
fn smooth_tracks_keep_tangent_flags_on_both_sides_of_a_step() -> Result<()> {
    let (_dir, root) = fixture()?;
    let source_bytes = serde_json::to_vec(&json!({"animations": {
        "animation.player.walk": {"loop": true, "bones": {"body": {"rotation": {
            "1.0": [0,0,0],
            "0.0": [0,0,0],
            "0.25": {"post": [80,0,0], "lerp_mode": "catmullrom"},
            "0.5": {"pre": [80,0,0], "post": [40,0,0], "lerp_mode": "catmullrom"}
        }}}},
        "animation.player.run": {"bones": {"body": {"rotation":{
            "0":0, "1":{"post":"q.life_time","lerp_mode":"catmullrom"}
        }}}},
        "animation.player.glide": {"bones": {"body":{"scale":{
            "0":1,"1":{"post":2,"lerp_mode":"bezier"}
        }}}}
    }}))?;
    fs::write(root.join("animations/player.animation.json"), &source_bytes)?;
    let bundle = source(&root)?.compile()?;
    assert_eq!(
        bundle.report.animations.player_clips,
        ["animation.player.walk"]
    );
    assert_eq!(bundle.report.animations.skipped.len(), 2);
    let player: Value = serde_json::from_slice(&member(
        &bundle.java,
        "assets/sculith/player_animations.json",
    )?)?;
    let track = &player["clips"][0]["channels"][0];
    let keys: Vec<[f32; 4]> = serde_json::from_value(track["keys"].clone())?;
    assert_eq!(keys[2], [0.5f32.next_down(), 80.0, 0.0, 0.0]);
    assert_eq!(keys[3], [0.5, 40.0, 0.0, 0.0]);
    assert_eq!(track["catmullrom"], json!([false, true, true, true, false]));
    assert_eq!(
        member(&bundle.bedrock, "animations/player.animation.json")?,
        source_bytes
    );
    Ok(())
}
