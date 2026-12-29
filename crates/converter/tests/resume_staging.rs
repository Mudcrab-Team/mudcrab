//! A resumed run must never certify a staged output that the current source,
//! converter schema or configuration did not produce.
//!
//! Every test builds a staging directory by hand: a marker file the converters
//! never emit stands in for a stale output, with a journal record describing
//! it. Reuse is then observable as the marker surviving the run; reconversion
//! replaces it with the bytes a fresh run produces.

mod common;

use converter::{
    AssetPipeline, PipelineConfig, PipelineReport,
    cache::{
        CONVERTER_SCHEMA_VERSION, StagedOutput, StagingJournal,
        asset_configuration_hash_for_schema, configuration_hash, hash_bytes, hash_file,
        load_staged_outputs,
    },
};
use std::{fs, path::PathBuf};
use tempfile::TempDir;
use tokio::sync::mpsc;

/// A marker standing in for the output of a previous run. It compiles as Luau,
/// so artifact validation accepts it, but no conversion produces it.
const MARKER: &[u8] = b"-- staged output from an earlier run\nreturn {}\n";

const KEY: &str = "scripts/one.pex";

struct Fixture {
    _temp: TempDir,
    data: PathBuf,
    output: PathBuf,
    staging: PathBuf,
    config: PipelineConfig,
}

impl Fixture {
    /// A data directory holding one script, and a staging directory named the
    /// way `PipelineConfig::validate` requires for `--resume-staging`.
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("Data");
        let output = temp.path().join("modern");
        let staging = output.with_extension(format!("staging-{}-1", std::process::id()));
        fs::create_dir_all(data.join("scripts")).unwrap();
        fs::create_dir_all(&staging).unwrap();
        converter::write_staging_owner_marker(&staging, &output).unwrap();
        let config = common::cpu_lod_config(&data, &output);
        Self {
            _temp: temp,
            data,
            output,
            staging,
            config,
        }
    }

    fn write_source(&self, name: &str) {
        fs::write(self.data.join("scripts/one.pex"), script(name)).unwrap();
    }

    /// Stages `MARKER` as the output of the current source.
    fn stage_marker(&self) {
        let target = self.staging.join("scripts/one.luau");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, MARKER).unwrap();
    }

    /// The record a previous run would have written for the staged output: the
    /// current source, schema and script ABI settings, and the marker's own bytes.
    fn marker_record(&self) -> StagedOutput {
        StagedOutput {
            schema_version: CONVERTER_SCHEMA_VERSION,
            configuration_hash: asset_configuration_hash_for_schema(
                &self.config,
                CONVERTER_SCHEMA_VERSION,
                "pex",
            )
            .unwrap(),
            source_hash: hash_bytes(&fs::read(self.data.join("scripts/one.pex")).unwrap()),
            output_size: MARKER.len() as u64,
            output_hash: hash_bytes(MARKER),
        }
    }

    fn write_record(&self, record: &StagedOutput) {
        let mut journal = StagingJournal::open(&self.staging).unwrap();
        journal.record(KEY, record).unwrap();
    }

    fn resumed_config(&self) -> PipelineConfig {
        let mut config = self.config.clone();
        config.resume_staging = Some(self.staging.clone());
        config
    }

    fn published_script(&self) -> Vec<u8> {
        fs::read(self.output.join("scripts/one.luau")).unwrap()
    }

    async fn run(&self, config: PipelineConfig) -> PipelineReport {
        AssetPipeline::run_async(config, progress_channel())
            .await
            .unwrap()
    }
}

fn script(name: &str) -> Vec<u8> {
    dummy_content::pex::minimal(name).unwrap()
}

fn progress_channel() -> mpsc::Sender<converter::ProgressEvent> {
    let (tx, mut rx) = mpsc::channel(64);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    tx
}

/// Converts the same source into a directory of its own, for comparison.
async fn fresh_conversion(config: &PipelineConfig) -> Vec<u8> {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("fresh");
    let mut fresh = config.clone();
    fresh.output_dir = output.clone();
    fresh.resume_staging = None;
    AssetPipeline::run_async(fresh, progress_channel())
        .await
        .unwrap();
    fs::read(output.join("scripts/one.luau")).unwrap()
}

#[tokio::test]
async fn reconverts_a_staged_output_when_its_source_changed() {
    let fixture = Fixture::new();
    // The record describes a script that has since been replaced.
    fixture.write_source("One");
    fixture.stage_marker();
    let stale = fixture.marker_record();
    fixture.write_record(&stale);
    fixture.write_source("Renamed");

    let report = fixture.run(fixture.resumed_config()).await;
    let expected = fresh_conversion(&fixture.config).await;

    assert_eq!(report.skipped, 0);
    assert!(report.complete);
    assert_eq!(
        fixture.published_script(),
        expected,
        "a staged output whose source changed was certified instead of converted"
    );
}

#[tokio::test]
async fn reconverts_a_staged_output_written_under_an_older_schema() {
    let fixture = Fixture::new();
    fixture.write_source("One");
    fixture.stage_marker();
    let stale = StagedOutput {
        schema_version: CONVERTER_SCHEMA_VERSION.saturating_sub(1),
        ..fixture.marker_record()
    };
    fixture.write_record(&stale);

    let report = fixture.run(fixture.resumed_config()).await;
    let expected = fresh_conversion(&fixture.config).await;

    assert_eq!(report.skipped, 0);
    assert_eq!(
        fixture.published_script(),
        expected,
        "a staged output from an older schema was certified instead of converted"
    );
}

/// A changed script ABI rejects otherwise matching staged script provenance.
#[tokio::test]
async fn reconverts_a_staged_output_written_under_a_different_configuration() {
    let fixture = Fixture::new();
    fixture.write_source("One");
    fixture.stage_marker();
    let mut other = fixture.config.clone();
    other.script_abi_version += 1;
    let stale = StagedOutput {
        configuration_hash: asset_configuration_hash_for_schema(
            &other,
            CONVERTER_SCHEMA_VERSION,
            "pex",
        )
        .unwrap(),
        ..fixture.marker_record()
    };
    assert_ne!(
        stale.configuration_hash,
        fixture.marker_record().configuration_hash,
        "the rejection must be caused by different script settings"
    );
    fixture.write_record(&stale);

    let report = fixture.run(fixture.resumed_config()).await;
    let expected = fresh_conversion(&fixture.config).await;

    assert_eq!(report.skipped, 0);
    assert_eq!(
        fixture.published_script(),
        expected,
        "a staged output from another configuration was certified instead of converted"
    );
}

/// A matching old full journal key does not become a current script settings proof.
#[tokio::test]
async fn reconverts_a_staged_output_with_matching_legacy_full_configuration() {
    let mut fixture = Fixture::new();
    fixture.config.record_reader = converter::config::RecordReader::Legacy;
    fixture.config.no_lod = true;
    fixture.write_source("One");
    fixture.stage_marker();
    assert_eq!(
        fixture.config.record_reader,
        converter::config::RecordReader::Legacy
    );
    let current = fixture.marker_record();
    let legacy = StagedOutput {
        configuration_hash: configuration_hash(&fixture.config).unwrap(),
        ..current.clone()
    };
    assert_ne!(legacy.configuration_hash, current.configuration_hash);
    fixture.write_record(&legacy);
    let report = fixture.run(fixture.resumed_config()).await;
    let expected = fresh_conversion(&fixture.config).await;

    assert!(report.complete);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.converted, 1);
    assert_eq!(report.cache_hits, 0);
    assert_ne!(expected, MARKER);
    assert_eq!(
        fixture.published_script(),
        expected,
        "a legacy full key was silently upgraded to script settings provenance"
    );
}

#[tokio::test]
async fn reconverts_a_damaged_staged_output() {
    let fixture = Fixture::new();
    fixture.write_source("One");
    fixture.stage_marker();
    let stale = fixture.marker_record();
    fixture.write_record(&stale);

    // The record still describes the whole marker; the file is truncated.
    let target = fixture.staging.join("scripts/one.luau");
    fs::write(&target, &MARKER[..MARKER.len() / 2]).unwrap();

    let report = fixture.run(fixture.resumed_config()).await;
    let expected = fresh_conversion(&fixture.config).await;

    assert_eq!(report.skipped, 0);
    assert_eq!(
        fixture.published_script(),
        expected,
        "a truncated staged output was certified instead of converted"
    );
}

#[tokio::test]
async fn ignores_staged_outputs_when_the_cache_is_invalidated() {
    let fixture = Fixture::new();
    fixture.write_source("One");
    fixture.stage_marker();
    let current = fixture.marker_record();
    fixture.write_record(&current);

    let mut invalidated = fixture.resumed_config();
    invalidated.invalidate_cache = true;
    let report = fixture.run(invalidated).await;
    let expected = fresh_conversion(&fixture.config).await;

    assert_eq!(report.skipped, 0);
    assert_eq!(
        fixture.published_script(),
        expected,
        "an invalidated run certified a staged output"
    );
}

#[tokio::test]
async fn reuses_a_staged_output_whose_provenance_is_current() {
    let fixture = Fixture::new();
    fixture.write_source("One");
    fixture.stage_marker();
    let current = fixture.marker_record();
    fixture.write_record(&current);

    let report = fixture.run(fixture.resumed_config()).await;

    assert_eq!(report.skipped, 0);
    assert!(report.complete);
    assert_eq!(
        fixture.published_script(),
        MARKER,
        "a staged output matching source, schema, configuration and bytes was converted again"
    );
}

#[tokio::test]
async fn changed_malformed_nif_does_not_publish_the_previous_staged_glb() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("Data");
    let output = temp.path().join("modern");
    let staging = output.with_extension(format!("staging-{}-1", std::process::id()));
    fs::create_dir_all(data.join("meshes")).unwrap();
    fs::create_dir_all(staging.join("meshes")).unwrap();
    converter::write_staging_owner_marker(&staging, &output).unwrap();
    let source = data.join("meshes/one.nif");
    let valid_nif = dummy_content::nif::static_shape(&dummy_content::nif::StaticShape {
        name: "One",
        positions: &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        normals: &[[0.0, 0.0, 1.0]; 3],
        uvs: &[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
        indices: &[[0, 1, 2]],
        diffuse: "textures/one.dds",
        normal_texture: "textures/one_n.dds",
    })
    .unwrap();
    fs::write(&source, &valid_nif).unwrap();

    let staged_glb = staging.join("meshes/one.glb");
    converter::mesh::MeshConverter::convert_nif_to_glb(&source, &staged_glb).unwrap();
    let output_bytes = fs::read(&staged_glb).unwrap();
    let config = common::cpu_lod_config(&data, &output);
    let mut journal = StagingJournal::open(&staging).unwrap();
    journal
        .record(
            "meshes/one.nif",
            &StagedOutput {
                schema_version: CONVERTER_SCHEMA_VERSION,
                configuration_hash: asset_configuration_hash_for_schema(
                    &config,
                    CONVERTER_SCHEMA_VERSION,
                    "nif",
                )
                .unwrap(),
                source_hash: hash_bytes(&valid_nif),
                output_size: output_bytes.len() as u64,
                output_hash: hash_bytes(&output_bytes),
            },
        )
        .unwrap();

    fs::write(&source, b"malformed NIF bytes").unwrap();
    let mut resumed = config;
    resumed.resume_staging = Some(staging);
    resumed.fail_fast = false;
    let report = AssetPipeline::run_async(resumed, progress_channel())
        .await
        .unwrap();

    assert!(!report.complete);
    assert_eq!(report.skipped, 1);
    assert!(
        !output.join("meshes/one.glb").exists(),
        "the old staged GLB was published after conversion of the changed NIF failed"
    );
}

#[tokio::test]
async fn fails_even_without_fail_fast_when_invalid_staged_output_cannot_be_removed() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("Data");
    let output = temp.path().join("modern");
    let staging = output.with_extension(format!("staging-{}-1", std::process::id()));
    fs::create_dir_all(data.join("meshes")).unwrap();
    fs::create_dir_all(staging.join("meshes/one.glb")).unwrap();
    converter::write_staging_owner_marker(&staging, &output).unwrap();
    fs::write(data.join("meshes/one.nif"), b"malformed NIF bytes").unwrap();
    let mut config = common::cpu_lod_config(&data, &output);
    config.resume_staging = Some(staging);
    config.fail_fast = false;

    let error = AssetPipeline::run_async(config, progress_channel())
        .await
        .unwrap_err();

    assert!(
        format!("{error:#}").contains("failed to remove invalid staged output"),
        "unexpected resume error: {error:#}"
    );
    assert!(
        !output.exists(),
        "a run with an unremovable output was published"
    );
}

#[tokio::test]
async fn does_not_publish_the_staging_journal() {
    let fixture = Fixture::new();
    fixture.write_source("One");

    fixture.run(fixture.resumed_config()).await;

    assert!(
        !StagingJournal::path_in(&fixture.output).exists(),
        "the staging journal shipped with the published assets"
    );
    assert!(fixture.output.join("conversion-manifest.json").is_file());
}

/// A later resume is judged against the journal this run writes, so read it
/// back from a run whose publish was refused, leaving the staging directory
/// and its journal in place.
#[tokio::test]
async fn records_provenance_for_every_output_it_stages() {
    let fixture = Fixture::new();
    fixture.write_source("One");
    fs::write(fixture.data.join("scripts/two.pex"), script("Two")).unwrap();
    let config = fixture.resumed_config();
    // publish_directory refuses to overwrite a stale backup, so the run stops
    // with a complete staging directory and nothing published.
    fs::write(
        fixture
            .output
            .with_extension(format!("backup-{}", std::process::id())),
        b"stale backup",
    )
    .unwrap();

    let error = AssetPipeline::run_async(config.clone(), progress_channel())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("stale backup"), "{error}");

    let records = load_staged_outputs(&fixture.staging).unwrap();
    assert_eq!(records.len(), 2);
    for name in ["one", "two"] {
        let key = format!("scripts/{name}.pex");
        let staged = fixture.staging.join(format!("scripts/{name}.luau"));
        let record = records
            .get(&key)
            .unwrap_or_else(|| panic!("no record for {key}"));
        assert_eq!(record.schema_version, CONVERTER_SCHEMA_VERSION);
        assert_eq!(
            record.configuration_hash,
            asset_configuration_hash_for_schema(&config, CONVERTER_SCHEMA_VERSION, "pex").unwrap()
        );
        assert_eq!(
            record.source_hash,
            hash_file(&fixture.staging.join(format!("vfs/scripts/{name}.pex"))).unwrap()
        );
        assert_eq!(record.output_size, fs::metadata(&staged).unwrap().len());
        assert_eq!(record.output_hash, hash_file(&staged).unwrap());
    }
}

/// Sentinel-file end-to-end proof: unrelated lookalike folders and unmarked older-converter
/// staging directories survive discovery, resume attempts, delete attempts, and full
/// publish (both fresh and resumed from a genuine converter-created staging folder).
#[tokio::test]
async fn unrelated_and_unmarked_staging_folders_survive_resume_delete_and_publish() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("Data");
    let parent = temp.path().join("MudcrabData");
    let output = parent.join("assets");
    fs::create_dir_all(data.join("scripts")).unwrap();
    fs::create_dir_all(&parent).unwrap();
    fs::write(data.join("scripts/one.pex"), script("One")).unwrap();

    let lookalike_backup = parent.join("assets.staging-backup");
    let lookalike_numeric = parent.join("assets.staging-2026-01");
    let legacy_unmarked = parent.join("assets.staging-4242-1731900000000000000");

    let protected = [
        (&lookalike_backup, b"sentinel backup".as_slice()),
        (&lookalike_numeric, b"sentinel numeric".as_slice()),
        (&legacy_unmarked, b"sentinel legacy".as_slice()),
    ];
    for (folder, content) in protected {
        fs::create_dir_all(folder.join("vfs")).unwrap();
        fs::write(folder.join("important.txt"), content).unwrap();
        fs::write(folder.join("vfs/keep.txt"), content).unwrap();
    }
    fs::write(
        legacy_unmarked.join(converter::cache::STAGING_JOURNAL_FILE),
        b"",
    )
    .unwrap();

    let assert_sentinels_intact = || {
        for (folder, content) in protected {
            assert_eq!(
                fs::read(folder.join("important.txt")).unwrap(),
                content,
                "sentinel lost in {}",
                folder.display()
            );
            assert_eq!(
                fs::read(folder.join("vfs/keep.txt")).unwrap(),
                content,
                "vfs sentinel lost in {}",
                folder.display()
            );
        }
    };

    // 1. Discovery refuses all three as resumable and flags only the unmarked strict-name ones.
    let discovery = converter::discover_staging(&output);
    assert_eq!(discovery.resumable, None);
    assert_eq!(discovery.older_verified, 0);
    assert_eq!(
        discovery.unverified,
        vec![legacy_unmarked.clone(), lookalike_numeric.clone()]
    );

    // 2. Resume and delete refuse every lookalike and unmarked folder without modifying files.
    for (folder, _) in protected {
        let mut resume_config = common::cpu_lod_config(&data, &output);
        resume_config.resume_staging = Some(folder.clone());
        assert!(
            AssetPipeline::run_async(resume_config, progress_channel())
                .await
                .is_err(),
            "resume accepted unverified folder {}",
            folder.display()
        );
        assert!(
            converter::delete_staging_dir(folder).is_err(),
            "delete accepted unverified folder {}",
            folder.display()
        );
        assert_sentinels_intact();
    }

    // 3. A real fresh conversion writes the ownership marker into its own staging folder,
    // is discoverable after stopping before publish, and publishes cleanly on resume without
    // shipping the marker or touching any lookalike or unmarked folder.
    fs::create_dir_all(&output).unwrap();
    let stale_backup = output.with_extension(format!("backup-{}", std::process::id()));
    fs::write(&stale_backup, b"hold publish").unwrap();
    let fresh_error =
        AssetPipeline::run_async(common::cpu_lod_config(&data, &output), progress_channel())
            .await
            .unwrap_err();
    assert!(
        fresh_error.to_string().contains("stale backup"),
        "{fresh_error}"
    );
    let converter_staging = fresh_error
        .staging
        .expect("converter kept its marked staging folder");
    assert!(
        converter_staging
            .join(converter::STAGING_OWNER_FILE)
            .is_file()
    );
    let (discovered_staging, older) = converter::find_resumable_staging(&output)
        .expect("converter-created staging must be discovered");
    assert_eq!(older, 0);
    assert_eq!(
        fs::canonicalize(&discovered_staging).unwrap(),
        fs::canonicalize(&converter_staging).unwrap()
    );
    assert_sentinels_intact();

    fs::remove_file(&stale_backup).unwrap();
    let mut resumed_config = common::cpu_lod_config(&data, &output);
    resumed_config.resume_staging = Some(converter_staging.clone());
    let report = AssetPipeline::run_async(resumed_config, progress_channel())
        .await
        .unwrap();
    assert!(report.complete);
    assert!(output.join("conversion-manifest.json").is_file());
    assert!(output.join("scripts/one.luau").is_file());
    assert!(
        !output.join(converter::STAGING_OWNER_FILE).exists(),
        "staging ownership marker must never be published into the output pack"
    );
    assert!(!converter_staging.exists());
    assert_sentinels_intact();
}
