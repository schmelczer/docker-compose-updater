use docker_compose_updater::compose::{parser::ComposeFile, updater::ComposeUpdater};
use docker_compose_updater::config::{Config, RegistryConfig, UpdateStrategy};
use docker_compose_updater::registry::{Client as RegistryClient, ImageRef};
use docker_compose_updater::scheduler::Scheduler;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use tempfile::{NamedTempFile, TempDir};

#[test]
fn test_scheduler_invalid_cron_expressions() {
    let invalid_crons = [
        "invalid cron",
        "0 0 25 * * *",
        "60 0 2 * * *",
        "",
        "0 0 2 * *",
    ];

    for cron in invalid_crons {
        let config = Config {
            compose_paths: vec![PathBuf::from("./test")],
            schedule: cron.to_string(),
            registries: HashMap::new(),
            update_strategy: UpdateStrategy::Latest,
            ignore_images: vec![],
            dry_run: true,
            ..Config::default()
        };

        assert!(
            Scheduler::new(config, None).is_err(),
            "Expected error for invalid cron expression: '{cron}'"
        );
    }
}

#[test]
fn test_scheduler_valid_cron_expressions() {
    let valid_crons = [
        "0 0 2 * * *",
        "0 30 1 * * *",
        "0 0 */6 * * *",
        "0 0 2 * * MON",
        "0 15 14 1 * *",
    ];

    for cron in valid_crons {
        let config = Config {
            compose_paths: vec![PathBuf::from("./test")],
            schedule: cron.to_string(),
            registries: HashMap::new(),
            update_strategy: UpdateStrategy::Latest,
            ignore_images: vec![],
            dry_run: true,
            ..Config::default()
        };

        assert!(
            Scheduler::new(config, None).is_ok(),
            "Expected success for valid cron expression: '{cron}'"
        );
    }
}

#[test]
fn test_compose_invalid_file_paths() {
    assert!(ComposeFile::read("/nonexistent/path/file.yml").is_err());

    let temp_dir = TempDir::new().unwrap();
    assert!(ComposeFile::read(temp_dir.path().to_str().unwrap()).is_err());
}

#[test]
fn test_compose_malformed_yaml() {
    // Missing services section -> no services found
    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(b"version: '3.8'\n").unwrap();
    let result = ComposeFile::read(temp_file.path().to_str().unwrap()).unwrap();
    assert!(result.images().unwrap().is_empty());

    // Empty file -> no services found
    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(b"").unwrap();
    let result = ComposeFile::read(temp_file.path().to_str().unwrap()).unwrap();
    assert!(result.images().unwrap().is_empty());

    // Valid services section with invalid version field -> still finds services
    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file
        .write_all(b"version: invalid\nservices:\n  web:\n    image: nginx:1.21.0\n")
        .unwrap();
    let result = ComposeFile::read(temp_file.path().to_str().unwrap()).unwrap();
    assert_eq!(result.images().unwrap().len(), 1);
}

#[test]
fn test_image_ref_parsing_edge_cases() {
    for image in ["", "nginx:", "nginx:invalid tag"] {
        assert!(ImageRef::parse(image).is_err());
    }

    // Missing tag defaults to "latest"
    let result = ImageRef::parse("nginx").unwrap();
    assert_eq!(result.tag, "latest");
    assert_eq!(result.name, "nginx");

    // Registry with namespace
    let result = ImageRef::parse("ghcr.io/user/app:v1").unwrap();
    assert_eq!(result.registry, "ghcr.io");
    assert_eq!(result.namespace, Some("user".to_string()));
    assert_eq!(result.name, "app");
    assert_eq!(result.tag, "v1");

    // Very long name shouldn't panic
    let long_name = "a".repeat(300);
    let _ = ImageRef::parse(&long_name);
}

#[test]
fn test_registry_unknown_registry() {
    let config = Config {
        compose_paths: vec![],
        schedule: "0 0 2 * * *".to_string(),
        registries: HashMap::new(),
        update_strategy: UpdateStrategy::Latest,
        ignore_images: vec![],
        dry_run: true,
        ..Config::default()
    };

    let registry_client = RegistryClient::new(config);

    let image_ref = ImageRef {
        registry: "unknown.registry.com".to_string(),
        namespace: Some("user".to_string()),
        name: "app".to_string(),
        tag: "1.0.0".to_string(),
    };

    let rt = tokio::runtime::Runtime::new().unwrap();
    let result = rt.block_on(registry_client.get_available_versions(&image_ref));
    assert!(result.is_err());

    let error_msg = result.unwrap_err().to_string();
    assert!(
        error_msg.contains("Unknown registry"),
        "Expected 'Unknown registry' in error, got: {error_msg}"
    );
}

#[tokio::test]
async fn test_compose_update_with_empty_paths() {
    let config = Config {
        compose_paths: vec![],
        ..create_test_config()
    };
    let updater = ComposeUpdater::new(config);

    let result = updater.update_all_compose_files().await;
    assert_eq!(result.files_found, 0);
    assert!(result.updated_files.is_empty());
    assert!(result.errors.is_empty());
}

#[tokio::test]
async fn scans_nested_files_and_continues_after_path_and_yaml_errors() {
    let directory = TempDir::new().unwrap();
    let nested = directory.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let valid = nested.join("stack.yaml");
    let content =
        "# No update: retain the original file\nservices: {app: {image: 'example:latest'}}\n";
    std::fs::write(&valid, content).unwrap();
    std::fs::write(
        directory.path().join("broken.yml"),
        "services: [invalid yaml",
    )
    .unwrap();
    std::fs::write(directory.path().join("ignored.txt"), "not YAML [").unwrap();
    let config = Config {
        compose_paths: vec![
            directory.path().join("missing"),
            directory.path().to_path_buf(),
        ],
        ..create_test_config()
    };
    let report = ComposeUpdater::new(config).update_all_compose_files().await;
    assert_eq!(report.yaml_scanned, 2);
    assert_eq!(report.files_found, 1);
    assert_eq!(report.errors.len(), 2);
    assert!(report.updated_files.is_empty());
    assert_eq!(std::fs::read_to_string(valid).unwrap(), content);
}

#[tokio::test]
async fn test_update_continues_after_service_failure() {
    // Two services point at registries absent from the config, so each fails
    // fast with "Unknown registry" (no network). With an empty registry map and
    // a non-semver tag, the third service is skipped without error. This proves
    // a failure on the first service no longer aborts the run before the second.
    let temp_dir = TempDir::new().unwrap();
    let compose_path = temp_dir.path().join("stack.yml");
    std::fs::write(
        &compose_path,
        "services:\n  \
           skipped:\n    image: nginx:latest\n  \
           bad_one:\n    image: unknown.registry.example/foo/app:1.0.0\n  \
           bad_two:\n    image: another.unknown.example/bar/app:2.0.0\n",
    )
    .unwrap();

    let config = Config {
        compose_paths: vec![temp_dir.path().to_path_buf()],
        schedule: "0 0 2 * * *".to_string(),
        registries: HashMap::new(),
        update_strategy: UpdateStrategy::Latest,
        ignore_images: vec![],
        dry_run: true,
        ..Config::default()
    };

    let updater = ComposeUpdater::new(config);
    let report = updater.update_all_compose_files().await;

    assert_eq!(report.files_found, 1);
    assert!(report.updated_files.is_empty());
    assert_eq!(
        report.errors.len(),
        2,
        "both failing services should be attempted and recorded, got: {:?}",
        report.errors
    );
}

#[tokio::test]
async fn test_scheduler_reports_failure_on_service_error() {
    // A degraded cycle (a service that cannot be resolved) must surface as an
    // error from run_once even though the run itself did not abort.
    let temp_dir = TempDir::new().unwrap();
    let compose_path = temp_dir.path().join("stack.yml");
    std::fs::write(
        &compose_path,
        "services:\n  bad:\n    image: unknown.registry.example/foo/app:1.0.0\n",
    )
    .unwrap();

    let config = Config {
        compose_paths: vec![temp_dir.path().to_path_buf()],
        schedule: "0 0 2 * * *".to_string(),
        registries: HashMap::new(),
        update_strategy: UpdateStrategy::Latest,
        ignore_images: vec![],
        dry_run: true,
        ..Config::default()
    };

    let scheduler = Scheduler::new(config, None).unwrap();
    assert!(
        scheduler.run_once().await.is_err(),
        "a cycle where a service fails to update should report an error"
    );
}

#[test]
fn test_config_edge_cases() {
    let minimal_config = Config {
        compose_paths: vec![],
        schedule: "0 0 2 * * *".to_string(),
        registries: HashMap::new(),
        update_strategy: UpdateStrategy::Latest,
        ignore_images: vec![],
        dry_run: true,
        ..Config::default()
    };

    assert!(Scheduler::new(minimal_config.clone(), None).is_ok());
    let _updater = ComposeUpdater::new(minimal_config.clone());
    assert!(!minimal_config.is_image_ignored("any-image:tag"));
}

#[test]
fn test_version_selection_with_mismatched_prefixes_suffixes() {
    use docker_compose_updater::strategy::select_target_version;
    use docker_compose_updater::version::VersionInfo;

    let strategy = create_test_config().update_strategy;

    let current_prefix = Some("v".to_string());
    let current_suffix = Some("-alpine".to_string());

    let available = [
        VersionInfo::from_tag("1.3.0").unwrap(),
        VersionInfo::from_tag("v1.3.0-ubuntu").unwrap(),
        VersionInfo::from_tag("release-1.1.5-alpine").unwrap(),
    ];

    let target = select_target_version(
        &strategy,
        &available,
        current_prefix.as_deref(),
        current_suffix.as_deref(),
    );
    assert!(
        target.is_none(),
        "No versions match both prefix 'v' and suffix '-alpine'"
    );
}

fn create_test_config() -> Config {
    let mut registries = HashMap::new();
    registries.insert(
        "docker.io".to_string(),
        RegistryConfig {
            trusted_auth_origins: vec![],
            url: "https://registry-1.docker.io".to_string(),
            auth_token: None,
            username: None,
        },
    );

    Config {
        compose_paths: vec![PathBuf::from("./test")],
        schedule: "0 0 2 * * *".to_string(),
        registries,
        update_strategy: UpdateStrategy::Latest,
        ignore_images: vec![],
        dry_run: true,
        ..Config::default()
    }
}

#[tokio::test]
async fn expired_schedule_stops_before_the_first_cycle() {
    let config = Config {
        schedule: "0 0 0 1 1 * 2000".into(),
        ..Config::default()
    };
    let scheduler = Scheduler::new(config, None).unwrap();
    let err = tokio::time::timeout(std::time::Duration::from_secs(1), scheduler.start())
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.to_string().contains("no future occurrences"));
}

#[test]
fn cli_respects_log_filter_and_reports_unrecognized_yaml_roots() {
    let root = TempDir::new().unwrap();
    let file = root.path().join("stack.yaml");
    std::fs::write(&file, "services: {web: {image: 'app:latest'}}").unwrap();
    let config = root.path().join("config");
    std::fs::write(
        &config,
        format!("compose_paths: ['{}']", root.path().display()),
    )
    .unwrap();
    let run = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_docker-compose-updater"))
            .args(["--config", config.to_str().unwrap(), "update"])
            .env("RUST_LOG", "error")
            .output()
            .unwrap()
    };
    let output = run();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    std::fs::write(file, "settings: {}").unwrap();
    let output = run();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("No compose files found"));
}
