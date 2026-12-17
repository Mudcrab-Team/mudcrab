//! Parity test proving `derive-grass` produces the exact same `grass_cache.rkyv` bytes as a
//! normal conversion for the same synthetic fixture input.

mod common;

use converter::{
    AssetPipeline, CheckMode,
    cache::hash_file,
    check_output,
    derive_grass::{DeriveGrassOptions, GRASS_CACHE_FILE, RECEIPT_FILE, run},
};
use dummy_content::{Entry, bsa, esm, layout};
use std::{fs, path::Path};

const PACKED_SETTINGS: [u8; 16] = [0xfc, 0xff, 0xfc, 0xff, 32, 0, 0, 0, 4, 0, 0, 0, 32, 0, 0, 0];

fn subrecord(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let length = u16::try_from(payload.len()).unwrap();
    [tag.as_slice(), &length.to_le_bytes(), payload].concat()
}

fn record(tag: &[u8; 4], id: u32, payload: Vec<u8>) -> Vec<u8> {
    let length = u32::try_from(payload.len()).unwrap();
    [
        tag.as_slice(),
        &length.to_le_bytes(),
        &[0; 4],
        &id.to_le_bytes(),
        &[0; 8],
        &payload,
    ]
    .concat()
}

fn generate_grass_data(data: &Path) {
    layout::prepare_directory(data, false).unwrap();
    layout::generate(
        data,
        layout::DEFAULT_SEED,
        layout::Formats::parse("dds,nif,pex,esm,lodsettings").unwrap(),
    )
    .unwrap();
    let plugin = esm::Plugin {
        author: layout::GENERATED_AUTHOR,
        worldspace: layout::GENERATED_WORLDSPACE,
        cells: &[esm::PRESET_EXTERIOR_CELL],
        model_path: layout::GENERATED_MODEL_PATH,
        diffuse: layout::GENERATED_DIFFUSE_PATH,
        normal_texture: layout::GENERATED_NORMAL_PATH,
    };
    let plugin_bytes = esm::plugin(&plugin).unwrap();
    fs::write(data.join("Skyrim.esm"), plugin_bytes).unwrap();
    fs::write(
        data.join("Skyrim - Misc.bsa"),
        bsa::v105(
            &[Entry {
                name: "LODSettings/GeneratedWorld.LOD",
                data: &PACKED_SETTINGS,
            }],
            bsa::Compression::None,
        )
        .unwrap(),
    )
    .unwrap();

    // Add a mod-owned grass rule linked to the generated terrain texture (LTEX 4).
    let header = [
        subrecord(b"MAST", b"Skyrim.esm\0"),
        subrecord(b"DATA", &[0; 8]),
    ]
    .concat();
    let mut rule = vec![37, 0, 90, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    for value in [12.0f32, 0.25, 0.5, 1.75] {
        rule.extend(value.to_le_bytes());
    }
    rule.extend([0; 4]);
    let model = format!("{}\0", layout::GENERATED_MODEL_PATH);
    let grass = record(
        b"GRAS",
        0x0100_0801,
        [
            subrecord(b"EDID", b"ParityGrass\0"),
            subrecord(b"MODL", model.as_bytes()),
            subrecord(b"DATA", &rule),
        ]
        .concat(),
    );
    let texture = record(
        b"LTEX",
        4,
        [
            subrecord(b"TNAM", &2u32.to_le_bytes()),
            subrecord(b"GNAM", &0x0100_0801u32.to_le_bytes()),
        ]
        .concat(),
    );
    fs::write(
        data.join("Grass.esp"),
        [record(b"TES4", 0, header), grass, texture].concat(),
    )
    .unwrap();
}

fn copy_dir_recursive(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

#[tokio::test]
async fn derive_grass_matches_normal_conversion_output_byte_for_byte() {
    let directory = tempfile::tempdir().unwrap();
    let data = directory.path().join("Data");
    let registered = directory.path().join("registered");
    generate_grass_data(&data);

    let mut config = common::cpu_lod_config(&data, &registered);
    config.no_lod = true;
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let converted = AssetPipeline::run_async(config, tx).await.unwrap();
    drain.await.unwrap();
    assert!(converted.complete, "{converted:?}");

    let converted_cache = fs::read(registered.join(GRASS_CACHE_FILE)).unwrap();
    let manifest_hash = hash_file(&registered.join("conversion-manifest.json")).unwrap();
    let integration_hash = hash_file(&registered.join("integration-report.json")).unwrap();
    let registry = directory.path().join("packs.json");
    fs::write(
        &registry,
        serde_json::to_vec_pretty(&serde_json::json!({
            "fixture": {
                "path": registered.display().to_string(),
                "manifests": {
                    "conversion-manifest.json": manifest_hash,
                    "integration-report.json": integration_hash,
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Case 1: clone without grass_cache.rkyv (simulates a pack converted before grass caching).
    let fresh_clone = directory.path().join("clone-fresh");
    copy_dir_recursive(&registered, &fresh_clone);
    fs::remove_file(fresh_clone.join(GRASS_CACHE_FILE)).unwrap();
    let fresh_report = run(&DeriveGrassOptions {
        target: fresh_clone.clone(),
        registry: registry.clone(),
        clone_of: "fixture".to_string(),
        force: false,
        converter_head: Some("test-head".to_string()),
        command: vec!["converter".to_string(), "derive-grass".to_string()],
    })
    .unwrap();
    assert_eq!(fresh_report.bake.baked_cells, 1);
    assert!(
        fresh_report.bake.warnings().is_empty(),
        "{:?}",
        fresh_report.bake.warnings()
    );
    assert_eq!(fs::read(&fresh_report.cache).unwrap(), converted_cache);
    assert!(fresh_clone.join(RECEIPT_FILE).is_file());
    let fresh_check = check_output(&fresh_clone, CheckMode::Full, |_, _| {}).unwrap();
    assert!(
        fresh_check.problems.is_empty(),
        "{:?}",
        fresh_check.problems
    );

    // Case 2: clone that already has grass_cache.rkyv replaced via --force.
    let replace_clone = directory.path().join("clone-replace");
    copy_dir_recursive(&registered, &replace_clone);
    let replace_report = run(&DeriveGrassOptions {
        target: replace_clone,
        registry: registry.clone(),
        clone_of: "fixture".to_string(),
        force: true,
        converter_head: Some("test-head".to_string()),
        command: vec![
            "converter".to_string(),
            "derive-grass".to_string(),
            "--force".to_string(),
        ],
    })
    .unwrap();
    assert_eq!(replace_report.bake.baked_cells, 1);
    assert!(
        replace_report.bake.warnings().is_empty(),
        "{:?}",
        replace_report.bake.warnings()
    );
    assert_eq!(fs::read(&replace_report.cache).unwrap(), converted_cache);
    let receipt: serde_json::Value =
        serde_json::from_slice(&fs::read(&replace_report.receipt).unwrap()).unwrap();
    assert_eq!(receipt["clone_of"]["manifest_lists_grass_cache"], true);
    assert_eq!(
        receipt["grass_cache_format"],
        shared::grass::GRASS_CACHE_VERSION
    );

    // Registered pack was never touched and direct derivation into it is refused.
    assert_eq!(
        fs::read(registered.join(GRASS_CACHE_FILE)).unwrap(),
        converted_cache
    );
    assert!(!registered.join(RECEIPT_FILE).exists());
    let refusal = run(&DeriveGrassOptions {
        target: registered,
        registry,
        clone_of: "fixture".to_string(),
        force: true,
        converter_head: None,
        command: Vec::new(),
    })
    .unwrap_err();
    assert!(
        format!("{refusal:#}").contains("is the registered pack"),
        "{refusal:#}"
    );
}
