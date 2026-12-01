use super::parser::{ComposeFile, ServiceImage};
use crate::config::{Config, UpdateStrategy};
use crate::registry::{Client as RegistryClient, ImageRef};
use crate::strategy::select_target_version;
use crate::version::VersionInfo;
use anyhow::Result;
use futures_util::{stream, StreamExt};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

pub struct ComposeUpdater {
    config: Config,
    registry_client: RegistryClient,
}

#[derive(Default)]
pub struct UpdateReport {
    pub yaml_scanned: usize,
    pub files_found: usize,
    pub updated_files: Vec<String>,
    pub skipped_services: Vec<String>,
    pub errors: Vec<String>,
}

struct PendingFile {
    file: ComposeFile,
    tags: BTreeMap<String, String>,
    remaining_services: usize,
}

struct Lookup {
    file: PathBuf,
    service: ServiceImage,
    current: VersionInfo,
}

// Group by registry, then repository. Tags and errors live for one lookup only.
type RegistryJobs = BTreeMap<String, BTreeMap<String, Vec<Lookup>>>;

impl ComposeUpdater {
    pub fn new(config: Config) -> Self {
        let registry_client = RegistryClient::new(config.clone());
        Self {
            config,
            registry_client,
        }
    }

    pub async fn update_all_compose_files(&self) -> UpdateReport {
        let mut report = UpdateReport::default();
        let mut seen = HashSet::new();
        let mut pending = HashMap::new();
        let mut jobs = RegistryJobs::new();
        for root in &self.config.compose_paths {
            // Explicit roots may be symlinks. Confine nested links to the resolved root.
            let root = match root.canonicalize() {
                Ok(path) => path,
                Err(e) => {
                    report.errors.push(format!("path {}: {e}", root.display()));
                    continue;
                }
            };
            let entries = walkdir::WalkDir::new(&root)
                .follow_links(true)
                .into_iter()
                .filter_entry(|entry| {
                    !entry.path_is_symlink()
                        || entry
                            .path()
                            .canonicalize()
                            .is_ok_and(|path| path.starts_with(&root))
                });
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        report.errors.push(format!("path {}: {e}", root.display()));
                        continue;
                    }
                };
                let path = entry.path();
                if !entry.file_type().is_file()
                    || (entry.depth() != 0
                        && !matches!(
                            path.extension().and_then(|e| e.to_str()),
                            Some("yml" | "yaml")
                        ))
                {
                    continue;
                }
                let path = match path.canonicalize() {
                    Ok(path) if path.starts_with(&root) => path,
                    Ok(_) => continue,
                    Err(e) => {
                        report.errors.push(format!("file {}: {e}", path.display()));
                        continue;
                    }
                };
                if !seen.insert(path.clone()) {
                    continue;
                }
                report.yaml_scanned += 1;
                match self.plan_file(&path, entry.depth() == 0, &mut jobs, &mut report) {
                    Ok(Some(file)) => {
                        pending.insert(path.to_owned(), file);
                    }
                    Ok(None) => {}
                    Err(e) => report
                        .errors
                        .push(format!("file {}: {e:#}", path.display())),
                }
            }
        }

        // Progress on one registry never waits for another registry's cooldown.
        let registries = jobs.into_values().map(|repos| {
            Box::pin(stream::iter(repos.into_values()).then(|uses| async move {
                let versions = self
                    .registry_client
                    .get_available_versions(&uses[0].service.image_ref)
                    .await;
                (uses, versions)
            }))
        });
        let mut completed = stream::select_all(registries);
        while let Some((uses, versions)) = completed.next().await {
            for usage in uses {
                let path = usage.file;
                let service = usage.service;
                let file = pending
                    .get_mut(&path)
                    .expect("service belongs to a pending file");
                match &versions {
                    Ok(versions) => {
                        if let Some(tag) = choose_new_tag(
                            &service.image_ref,
                            &usage.current,
                            versions,
                            &self.config.update_strategy,
                        ) {
                            file.tags.insert(service.service_name, tag);
                        }
                    }
                    Err(e) => report.errors.push(format!(
                        "service {} in {} ({}): {e:#}",
                        service.service_name,
                        path.display(),
                        service.image_ref
                    )),
                }
                file.remaining_services -= 1;
                if file.remaining_services == 0 {
                    let file = pending.remove(&path).unwrap();
                    if let Err(e) = self.finish_file(&path, file, &mut report) {
                        report
                            .errors
                            .push(format!("file {}: {e:#}", path.display()));
                    }
                }
            }
        }
        report
    }

    fn plan_file(
        &self,
        path: &Path,
        explicit: bool,
        jobs: &mut RegistryJobs,
        report: &mut UpdateReport,
    ) -> Result<Option<PendingFile>> {
        let Some(file) = ComposeFile::read_candidate(path, explicit)? else {
            return Ok(None);
        };
        report.files_found += 1;
        let scan = file.scan_images()?;
        report.errors.extend(
            scan.errors
                .into_iter()
                .map(|e| format!("{}: {e}", path.display())),
        );
        report.skipped_services.extend(
            scan.skipped
                .into_iter()
                .map(|s| format!("{}: {s}", path.display())),
        );
        let mut remaining_services = 0;
        for service in scan.images {
            let image = &service.image_ref;
            let repository = image.repository();
            let qualified = format!("{}/{repository}:{}", image.registry, image.tag);
            let reason = if self.config.is_image_ignored(&qualified)
                || self.config.is_image_ignored(&service.original)
            {
                "ignored by configuration"
            } else if let Some(current) = VersionInfo::from_tag(&image.tag) {
                jobs.entry(image.registry.clone())
                    .or_default()
                    .entry(repository)
                    .or_default()
                    .push(Lookup {
                        file: path.to_owned(),
                        service,
                        current,
                    });
                remaining_services += 1;
                continue;
            } else {
                "unversioned tag"
            };
            report.skipped_services.push(format!(
                "{}: {}: {reason}",
                path.display(),
                service.service_name
            ));
        }
        Ok((remaining_services > 0).then(|| PendingFile {
            file,
            remaining_services,
            tags: BTreeMap::new(),
        }))
    }

    fn finish_file(
        &self,
        path: &Path,
        pending: PendingFile,
        report: &mut UpdateReport,
    ) -> Result<()> {
        if pending.tags.is_empty() {
            return Ok(());
        }
        let (content, applied) = pending.file.replace_image_tags(&pending.tags)?;
        for service in pending
            .tags
            .keys()
            .filter(|s| !applied.contains(s.as_str()))
        {
            report.errors.push(format!(
                "service {service} in {}: could not safely edit the image tag in place",
                path.display()
            ));
        }
        if !applied.is_empty() {
            if !self.config.dry_run {
                super::write::replace(path, &pending.file.original_content, &content)?;
            }
            let action = if self.config.dry_run {
                "Would update"
            } else {
                "Updated"
            };
            for service in applied {
                info!(
                    "{action} {service} in {} to tag {}",
                    path.display(),
                    pending.tags[service]
                );
            }
            report.updated_files.push(path.display().to_string());
        }
        Ok(())
    }
}

/// Chooses the new tag for `image_ref`, or `None` when no suitable
/// upgrade exists. The selected version must share the current tag's prefix and
/// suffix and be strictly higher than the current version, which prevents both
/// downgrades and no-op rewrites to the same version.
fn choose_new_tag(
    image_ref: &ImageRef,
    current: &VersionInfo,
    available_versions: &[VersionInfo],
    strategy: &UpdateStrategy,
) -> Option<String> {
    // Warn here rather than inside the selector: this is the innermost scope that
    // knows *which* image was skipped, and a bare "no matching versions" line is
    // undiagnosable in a run covering dozens of services.
    let Some(target) = select_target_version(
        strategy,
        available_versions,
        current.prefix.as_deref(),
        current.suffix.as_deref(),
    ) else {
        warn!(
            "No {:?} candidate for {} (prefix {:?}, suffix {:?}) among {} parseable registry tags",
            strategy,
            image_ref,
            current.prefix,
            current.suffix,
            available_versions.len()
        );
        return None;
    };

    if !target.compare(current).is_gt() {
        debug!("{} is already at or above the target {}", image_ref, target);
        return None;
    }

    Some(target.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RegistryConfig;
    use axum::{routing::get, Json, Router};
    use std::fs;
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn test_edits_during_registry_lookup_are_preserved() {
        for edit in [
            Some("services:\n  web:\n    image: test.registry/app:1.0.0\n# User comment\n"),
            Some("services:\n  web:\n    image: test.registry/app:3.0.0\n"),
            None,
        ] {
            check_update_during_lookup(
                "services:\n  web:\n    image: test.registry/app:1.0.0\n",
                edit,
                true,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn test_unchanged_file_is_updated_after_registry_lookup() {
        for original in [
            "services: {web: {image: 'test.registry/app:1.0.0', ports: ['80:80']}}",
            "x-base: &base {image: 'test.registry/app:1.0.0', ports: ['80:80']}\nservices: {web: *base}",
            "x-base: &base {image: 'test.registry/app:1.0.0', ports: ['80:80']}\nservices:\n  web:\n    <<: *base\n  build_only: {image: '', build: .}",
            r#"
x-base: &base {KEY: correct}
x-derived: &derived {<<: *base}
services:
  web:
    image: test.registry/app:1.0.0
    environment:
      <<: [*derived, {KEY: wrong}]
"#,
        ] {
            check_update_during_lookup(original, None, false).await;
        }
    }

    async fn check_update_during_lookup(original: &str, edit: Option<&str>, change_file: bool) {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("compose.yaml");
        fs::write(&path, original).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server_path = path.clone();
        let edit = edit.map(str::to_owned);
        let server_edit = edit.clone();
        let app = Router::new().route(
            "/v2/app/tags/list",
            get(move || {
                let path = server_path.clone();
                let edit = server_edit.clone();
                async move {
                    // Apply an edit while the updater is awaiting the registry.
                    if change_file {
                        match edit {
                            Some(content) => fs::write(path, content).unwrap(),
                            None => fs::remove_file(path).unwrap(),
                        }
                    }
                    Json(serde_json::json!({"name": "app", "tags": ["1.0.0", "2.0.0"]}))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut config = Config {
            compose_paths: vec![path.clone()],
            update_strategy: UpdateStrategy::Latest,
            dry_run: false,
            registry_request_interval_ms: 0,
            ..Config::default()
        };
        config.registries.insert(
            "test.registry".to_string(),
            RegistryConfig {
                trusted_auth_origins: vec![],
                url,
                auth_token: None,
                username: None,
            },
        );
        let report = ComposeUpdater::new(config).update_all_compose_files().await;
        server.abort();

        if change_file {
            assert!(report.updated_files.is_empty());
            assert_eq!(report.errors.len(), 1);
            if let Some(edit) = edit {
                assert_eq!(fs::read_to_string(path).unwrap(), edit);
                assert!(report.errors[0].contains("changed"), "{:?}", report.errors);
            } else {
                assert!(!path.exists(), "a deleted file must not be recreated");
            }
        } else {
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(report.updated_files, vec![path.to_string_lossy()]);
            let updated = fs::read_to_string(path).unwrap();
            assert_eq!(
                updated,
                original.replacen("test.registry/app:1.0.0", "test.registry/app:2.0.0", 1)
            );
            let parsed = ComposeFile::parse(&updated).unwrap();
            assert_eq!(
                parsed.document["services"]["web"]["image"],
                "test.registry/app:2.0.0"
            );
        }
    }

    fn version_infos(tags: &[&str]) -> Vec<VersionInfo> {
        tags.iter()
            .map(|t| VersionInfo::from_tag(t).unwrap())
            .collect()
    }

    #[test]
    fn test_choose_new_tag_upgrades_to_higher_version() {
        let image = ImageRef::parse("nginx:1.25.0").unwrap();
        let current = VersionInfo::from_tag(&image.tag).unwrap();
        let available = version_infos(&["1.25.0", "1.26.0", "1.24.0"]);

        let result = choose_new_tag(&image, &current, &available, &UpdateStrategy::Latest);
        assert_eq!(result, Some("1.26.0".to_string()));
    }

    #[test]
    fn test_choose_new_tag_prevents_downgrade() {
        let image = ImageRef::parse("nginx:1.25.0").unwrap();
        let current = VersionInfo::from_tag(&image.tag).unwrap();
        // Registry only offers older versions.
        let available = version_infos(&["1.24.0", "1.23.5"]);

        let result = choose_new_tag(&image, &current, &available, &UpdateStrategy::Latest);
        assert!(result.is_none(), "should never downgrade");
    }

    #[test]
    fn test_choose_new_tag_skips_equal_version() {
        let image = ImageRef::parse("nginx:1.25.0").unwrap();
        let current = VersionInfo::from_tag(&image.tag).unwrap();
        let available = version_infos(&["1.25.0"]);

        let result = choose_new_tag(&image, &current, &available, &UpdateStrategy::Latest);
        assert!(result.is_none(), "no rewrite when already on the latest");
    }

    #[test]
    fn test_choose_new_tag_respects_prefix_and_suffix() {
        let image = ImageRef::parse("nginx:v1.25.0-alpine").unwrap();
        let current = VersionInfo::from_tag(&image.tag).unwrap();
        let available = vec![
            VersionInfo::from_tag("v1.26.0-alpine").unwrap(),
            VersionInfo::from_tag("1.27.0").unwrap(), // no matching prefix/suffix
            VersionInfo::from_tag("v1.26.0").unwrap(), // missing suffix
        ];

        let result = choose_new_tag(&image, &current, &available, &UpdateStrategy::Latest);
        assert_eq!(result, Some("v1.26.0-alpine".to_string()));
    }
}

#[cfg(all(test, unix))]
mod discovery_tests {
    use super::*;
    use axum::{routing::get, Json, Router};
    use std::{
        fs,
        os::unix::fs::{symlink, PermissionsExt},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn discovery_and_lookup_scope_and_lossless_updates() {
        let directory = TempDir::new().unwrap();
        let root = directory.path().join("stacks");
        let outside = directory.path().join("other");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        let contents = "services:\n  db: {image: db:23.3.7.5-alpine}\n";
        let stack = root.join("compose.yml");
        fs::write(&stack, contents).unwrap();
        fs::set_permissions(&stack, fs::Permissions::from_mode(0o640)).unwrap();
        #[cfg(target_os = "linux")]
        xattr::set(&stack, "user.review-test", b"preserve").unwrap();
        fs::write(outside.join("external.yml"), contents).unwrap();
        symlink(&outside, root.join("external")).unwrap();
        symlink(&stack, root.join("alias.yml")).unwrap();
        fs::write(root.join("settings.yml"), "settings: true").unwrap();
        fs::write(root.join("other.yaml"), "[something, else]").unwrap();
        let second = root.join("worker.yml");
        fs::write(&second, "services:\n  worker: {image: db:24.04}\n  ignored: {image: docker.io/library/skip:1.0}\n  parameter: {image: 'db:${VERSION}'}\n  broken: {image: 'bad tag'}\n").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().route("/v2/library/db/tags/list", get(move || {
            count.fetch_add(1, Ordering::Relaxed);
            async { Json(serde_json::json!({"name":"library/db","tags":["23.3.7.6-alpine", "24.10"]})) }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config = Config {
            compose_paths: vec![root, stack.clone()],
            update_strategy: UpdateStrategy::Latest,
            ignore_images: vec!["docker.io/library/skip".into()],
            registry_request_interval_ms: 0,
            ..Config::default()
        };
        config.registries.get_mut("docker.io").unwrap().url = url;
        let updater = ComposeUpdater::new(config);
        let report = updater.update_all_compose_files().await;
        assert_eq!(report.files_found, 2);
        assert_eq!(report.yaml_scanned, 4);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(report.errors[0].contains("invalid image"));
        assert_eq!(report.skipped_services.len(), 2);
        assert_eq!(report.updated_files.len(), 2);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(fs::read_to_string(second).unwrap().contains("db:24.10"));
        assert_eq!(
            fs::read_to_string(&stack).unwrap(),
            contents.replace(".7.5", ".7.6")
        );
        assert_eq!(
            fs::metadata(&stack).unwrap().permissions().mode() & 0o777,
            0o640
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            xattr::get(&stack, "user.review-test").unwrap().unwrap(),
            b"preserve"
        );
        assert_eq!(
            fs::read_to_string(outside.join("external.yml")).unwrap(),
            contents
        );

        updater.update_all_compose_files().await;
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        server.abort();
    }
}
