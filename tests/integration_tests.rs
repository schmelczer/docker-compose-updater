use docker_compose_updater::compose::{parser::ComposeFile, updater::ComposeUpdater};
use docker_compose_updater::config::{Config, RegistryConfig, UpdateStrategy};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use tempfile::NamedTempFile;

#[tokio::test]
async fn test_compose_file_parsing() {
    let compose_content = r#"
version: '3.8'
services:
  web:
    image: nginx:1.21.0  # Web server
    ports:
      - "80:80"

  db:
    image: postgres:13.7
    environment:
      POSTGRES_DB: myapp

  redis:
    image: redis:6.2.1-alpine
    ports:
      - "6379:6379"
"#;

    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(compose_content.as_bytes()).unwrap();

    let result = ComposeFile::read(temp_file.path().to_str().unwrap()).unwrap();

    assert_eq!(result.images().unwrap().len(), 3);

    assert_eq!(result.images().unwrap()[0].service_name, "web");
    assert_eq!(result.images().unwrap()[0].image_ref.name, "nginx");
    assert_eq!(result.images().unwrap()[0].image_ref.tag, "1.21.0");
    assert_eq!(result.images().unwrap()[0].image_ref.registry, "docker.io");

    assert_eq!(result.images().unwrap()[1].service_name, "db");
    assert_eq!(result.images().unwrap()[1].image_ref.name, "postgres");
    assert_eq!(result.images().unwrap()[1].image_ref.tag, "13.7");

    assert_eq!(result.images().unwrap()[2].service_name, "redis");
    assert_eq!(result.images().unwrap()[2].image_ref.name, "redis");
    assert_eq!(result.images().unwrap()[2].image_ref.tag, "6.2.1-alpine");
}

#[tokio::test]
async fn test_yaml_updates_preserve_other_values() {
    let compose_content = r#"
version: '3.8'
services:
  web:
    image: nginx:1.21.0  # This is a comment
    ports:
      - "80:80"

  # This is another comment
  db:
    image: "postgres:13.7"  # Database comment with quotes
    environment:
      POSTGRES_DB: myapp
"#;

    let mut file = ComposeFile::parse(compose_content).unwrap();
    let mut expected = file.document.clone();
    expected["services"]["web"]["image"] = "nginx:1.22.0".into();
    expected["services"]["db"]["image"] = "postgres:14.0".into();

    file.set_image("web", "nginx:1.22.0").unwrap();
    file.set_image("db", "postgres:14.0").unwrap();
    let yaml = serde_yaml::to_string(&file.document).unwrap();
    assert!(!yaml.contains('#'));
    assert_eq!(
        serde_yaml::from_str::<serde_yaml::Value>(&yaml).unwrap(),
        expected
    );
}

#[tokio::test]
async fn test_empty_compose_paths() {
    let config = Config {
        compose_paths: vec![],
        ..create_test_config()
    };
    let updater = ComposeUpdater::new(config);

    let result = updater.update_all_compose_files().await;
    assert_eq!(result.files_found, 0);
    assert!(result.updated_files.is_empty());
}

#[test]
fn test_config_defaults_and_image_filtering() {
    let config = Config::default();

    assert_eq!(config.schedule, "0 0 2 * * *");
    assert_eq!(
        config.update_strategy,
        UpdateStrategy::LatestPatchOfPreviousMinor
    );
    assert!(!config.dry_run);
    assert!(config.registries.contains_key("docker.io"));
    assert!(config.registries.contains_key("ghcr.io"));

    let config_with_ignores = Config {
        ignore_images: vec!["localhost".to_string(), "127.0.0.1".to_string()],
        ..Config::default()
    };

    assert!(config_with_ignores.is_image_ignored("localhost:5000/myapp:latest"));
    assert!(config_with_ignores.is_image_ignored("127.0.0.1:5000/myapp:latest"));
    assert!(!config_with_ignores.is_image_ignored("nginx:1.21.0"));
}

#[test]
fn test_env_var_substitution() {
    std::env::set_var("TEST_TOKEN", "test_value_123");

    let test_yaml = r#"
registries:
  "test.registry":
    url: "https://test.registry"
    auth_token: "${TEST_TOKEN}"
"#;

    let expanded = Config::expand_env_vars(test_yaml);
    assert!(expanded.contains("test_value_123"));
    assert!(!expanded.contains("${TEST_TOKEN}"));

    std::env::remove_var("TEST_TOKEN");
}

#[test]
fn test_dollar_var_and_unset_var_expansion() {
    std::env::set_var("TEST_DOLLAR_TOKEN", "dollar_value_456");
    let expanded = Config::expand_env_vars("token: $TEST_DOLLAR_TOKEN");
    assert!(expanded.contains("dollar_value_456"));
    std::env::remove_var("TEST_DOLLAR_TOKEN");

    let expanded = Config::expand_env_vars("token: ${DEFINITELY_UNSET_VAR}");
    assert!(!expanded.contains("DEFINITELY_UNSET_VAR"));
    assert!(expanded.contains("token: "));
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
        update_strategy: UpdateStrategy::LatestPatchOfPreviousMinor,
        ignore_images: vec!["localhost".to_string()],
        dry_run: true,
        ..Config::default()
    }
}

#[tokio::test]
async fn slow_registry_does_not_delay_writes_for_independent_files() {
    use axum::{routing::get, Json, Router};
    use std::{fs, sync::Arc, time::Duration};
    use tokio::{net::TcpListener, sync::Notify};

    let root = tempfile::tempdir().unwrap();
    let fast = root.path().join("fast.yml");
    let slow = root.path().join("slow.yml");
    fs::write(&fast, "services: {app: {image: fast.test/app:1.0}}").unwrap();
    fs::write(&slow, "services: {app: {image: slow.test/app:1.0}}").unwrap();
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    let listing = || Json(serde_json::json!({"name":"app","tags":["2.0"]}));
    let app = Router::new()
        .route("/fast/v2/app/tags/list", get(async move || listing()))
        .route(
            "/slow/v2/app/tags/list",
            get(move || {
                let gate = gate.clone();
                async move {
                    gate.notified().await;
                    listing()
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = Config {
        compose_paths: vec![root.path().into()],
        update_strategy: UpdateStrategy::Latest,
        registry_request_interval_ms: 0,
        ..Config::default()
    };
    for name in ["slow", "fast"] {
        config.registries.insert(
            format!("{name}.test"),
            RegistryConfig {
                url: format!("http://{addr}/{name}"),
                trusted_auth_origins: vec![],
                username: None,
                auth_token: None,
            },
        );
    }
    let run =
        tokio::spawn(async move { ComposeUpdater::new(config).update_all_compose_files().await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fs::read_to_string(&fast).unwrap().contains("app:2.0") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(fs::read_to_string(&slow).unwrap().contains("app:1.0"));
    release.notify_one();
    let report = run.await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.updated_files.len(), 2);
    server.abort();
}
