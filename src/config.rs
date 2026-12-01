use anyhow::{ensure, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;
use tracing::{info, warn};

static ENV_VAR_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{([^}]+)\}|\$([A-Za-z_][A-Za-z0-9_]*)").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub compose_paths: Vec<PathBuf>,
    pub schedule: String,
    pub registries: HashMap<String, RegistryConfig>,
    pub update_strategy: UpdateStrategy,
    pub ignore_images: Vec<String>,
    pub dry_run: bool,
    /// Minimum time between requests to the same registry backend, including
    /// pagination, authentication and retries. lscr.io shares GHCR's budget.
    pub registry_request_interval_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryConfig {
    #[serde(default)]
    pub trusted_auth_origins: Vec<String>,
    pub url: String,
    pub auth_token: Option<String>,
    /// Basic-auth username paired with `auth_token` when exchanging a registry
    /// challenge for a bearer token. ghcr.io and GitLab ignore it (the token
    /// carries the identity), hence the "token" default; Docker Hub validates it
    /// and rejects anything but the real account name, so a `dckr_pat_…` token
    /// needs the owning username set here.
    pub username: Option<String>,
}

/// Username used with `auth_token` when a registry config does not set one.
pub const DEFAULT_AUTH_USERNAME: &str = "token";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum UpdateStrategy {
    #[default]
    LatestPatchOfPreviousMinor,
    Latest,
}

impl Default for Config {
    fn default() -> Self {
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
        registries.insert(
            "ghcr.io".to_string(),
            RegistryConfig {
                trusted_auth_origins: vec![],
                url: "https://ghcr.io".to_string(),
                auth_token: std::env::var("GITHUB_TOKEN").ok(),
                username: None,
            },
        );

        Self {
            compose_paths: vec![PathBuf::from(".")],
            schedule: "0 0 2 * * *".to_string(),
            registries,
            update_strategy: UpdateStrategy::LatestPatchOfPreviousMinor,
            ignore_images: vec![],
            dry_run: false,
            registry_request_interval_ms: 1000,
        }
    }
}

impl Config {
    pub fn load(config_path: PathBuf) -> Result<Self> {
        info!("Loading configuration from {}", config_path.display());
        let content = std::fs::read_to_string(config_path)?;
        let mut yaml: serde_yaml::Value = serde_yaml::from_str(&content)?;
        ensure!(yaml.is_mapping(), "Configuration must be a YAML mapping");
        // Expand scalar values after YAML parsing so credentials are always data.
        for (key, value) in yaml.as_mapping_mut().unwrap() {
            if key.as_str() == Some("registries") {
                if let Some(registries) = value.as_mapping_mut() {
                    for (mut name, registry) in std::mem::take(registries) {
                        expand_values(&mut name);
                        ensure!(
                            registries.insert(name, registry).is_none(),
                            "Duplicate expanded registry name"
                        );
                    }
                }
            }
            let substituted = value.as_str().is_some_and(|s| ENV_VAR_REGEX.is_match(s));
            expand_values(value);
            if substituted {
                match key.as_str() {
                    Some("dry_run") => {
                        *value = value
                            .as_str()
                            .unwrap()
                            .parse::<bool>()
                            .context("Invalid dry_run boolean")?
                            .into()
                    }
                    Some("registry_request_interval_ms") => {
                        *value = value
                            .as_str()
                            .unwrap()
                            .parse::<u64>()
                            .context("Invalid registry_request_interval_ms")?
                            .into()
                    }
                    _ => {}
                }
            }
        }
        let mut config: Self = serde_yaml::from_value(yaml)?;
        ensure!(
            config.ignore_images.iter().all(|s| !s.trim().is_empty()),
            "ignore_images contains an empty pattern"
        );
        ensure!(
            config
                .compose_paths
                .iter()
                .all(|p| !p.as_os_str().is_empty()),
            "compose_paths contains an empty path"
        );
        for (name, registry) in Self::default().registries {
            config.registries.entry(name).or_insert(registry);
        }
        for registry in config.registries.values_mut() {
            let url = reqwest::Url::parse(&registry.url).context("Invalid registry URL")?;
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "Invalid registry base URL"
            );
            for origin in &registry.trusted_auth_origins {
                let url =
                    reqwest::Url::parse(origin).context("Invalid trusted authentication origin")?;
                ensure!(
                    url.scheme() == "https"
                        && url.origin().ascii_serialization() == origin.trim_end_matches('/'),
                    "trusted_auth_origins must contain HTTPS origins"
                );
            }
            if registry.auth_token.as_deref() == Some("") {
                registry.auth_token = None;
            }
        }
        Ok(config)
    }

    pub fn expand_env_vars(content: &str) -> String {
        ENV_VAR_REGEX
            .replace_all(content, |caps: &regex::Captures| {
                let var_name = caps.get(1).or_else(|| caps.get(2)).unwrap().as_str();
                std::env::var(var_name).unwrap_or_else(|_| {
                    warn!(
                        "Environment variable `{}` referenced in config is not set; substituting an empty string",
                        var_name
                    );
                    String::new()
                })
            })
            .into_owned()
    }

    pub fn is_image_ignored(&self, image: &str) -> bool {
        self.ignore_images
            .iter()
            .any(|pattern| image.contains(pattern))
    }
}

fn expand_values(value: &mut serde_yaml::Value) {
    use serde_yaml::Value;
    match value {
        Value::String(s) => *s = Config::expand_env_vars(s),
        Value::Sequence(values) => values.iter_mut().for_each(expand_values),
        Value::Mapping(mapping) => mapping.values_mut().for_each(expand_values),
        _ => {}
    }
}
