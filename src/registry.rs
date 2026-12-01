use crate::config::{Config, RegistryConfig, DEFAULT_AUTH_USERNAME};
use crate::version::VersionInfo;
use anyhow::{anyhow, ensure, Context, Result};
use reqwest::{header::HeaderMap, Client as HttpClient, StatusCode};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};
use tokio::time::{sleep, sleep_until, Instant};
use tracing::warn;

#[cfg(all(test, unix))]
mod auth_tests;

// Registries implementing the distribution spec (Docker Hub, ghcr.io, lscr.io)
// cap `n` at 1000; a larger value is clamped, so 1000 minimises the number of
// requests (and thus 429s).
const OCI_PAGE_SIZE: usize = 1000;
// Bound work per image while leaving room for repositories with many build and
// architecture tags. Registry order does not guarantee version order, so a
// listing that exceeds this budget cannot be used to choose an update.
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PAGES: usize = 1024;
const SCAN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_COOLDOWN: Duration = Duration::from_secs(5 * 60);
const CREDENTIAL_RECHECK: Duration = Duration::from_secs(5 * 60);
const MAX_TAGS_SCANNED: usize = 250_000;
const MAX_RETRY_ATTEMPTS: u32 = 5;
const MAX_AUTH_ATTEMPTS: u32 = 2;
const INITIAL_RETRY_DELAY_SECS: u64 = 1;
const INITIAL_RATE_LIMIT_DELAY_SECS: u64 = 5;
const HTTP_TIMEOUT_SECS: u64 = 30;
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
// Evict idle keep-alive connections well before registries (Docker Hub, GHCR,
// lscr.io) close them server-side. Reusing a connection the server has already
// dropped is what surfaces as "connection closed before message completed";
// recycling early makes that race rare, and `fetch_with_retry` covers the rest.
const POOL_IDLE_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone)]
pub struct ImageRef {
    pub registry: String,
    pub namespace: Option<String>,
    pub name: String,
    pub tag: String,
}

impl ImageRef {
    pub(crate) fn repository(&self) -> String {
        match &self.namespace {
            Some(namespace) => format!("{}/{}", namespace, self.name),
            None if self.registry == "docker.io" => {
                format!("library/{}", self.name)
            }
            None => self.name.clone(),
        }
    }

    pub fn parse(image: &str) -> Result<Self> {
        let reference: oci_spec::distribution::Reference = image.parse()?;
        let repository = reference.repository();
        // Keep short Docker Hub references short when writing updates.
        let repository = if reference.registry() == "docker.io" && !image.contains('/') {
            repository.strip_prefix("library/").unwrap_or(repository)
        } else {
            repository
        };
        let (namespace, name) = match repository.rsplit_once('/') {
            Some((namespace, name)) => (Some(namespace.to_owned()), name),
            None => (None, repository),
        };
        Ok(Self {
            registry: reference.registry().to_owned(),
            namespace,
            name: name.to_owned(),
            tag: reference.tag().unwrap_or("latest").to_owned(),
        })
    }
}

impl std::fmt::Display for ImageRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.registry == "docker.io" {
            match &self.namespace {
                Some(ns) => write!(f, "{}/{}:{}", ns, self.name, self.tag),
                None => write!(f, "{}:{}", self.name, self.tag),
            }
        } else {
            match &self.namespace {
                Some(ns) => write!(f, "{}/{}/{}:{}", self.registry, ns, self.name, self.tag),
                None => write!(f, "{}/{}:{}", self.registry, self.name, self.tag),
            }
        }
    }
}

/// A fully-read HTTP response. The body is read inside the retry scope so that a
/// connection dropped mid-body is retried like any other transport failure;
/// callers therefore receive the body as an owned string rather than a streaming
/// `Response`, while retaining the status and headers they need.
struct FetchResult {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

pub struct Client {
    http_client: HttpClient,
    config: Config,
    credentials_rejected: Mutex<HashMap<String, Instant>>,
    /// Shared across pages and images so a successful request does not reset
    /// pacing, and exhausting one image's retries does not bypass a cooldown.
    next_request_at: Mutex<HashMap<String, Instant>>,
}

impl Client {
    pub fn new(config: Config) -> Self {
        let http_client = HttpClient::builder()
            .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            // A redirect may carry credentials only within the original origin.
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10
                    || attempt
                        .previous()
                        .first()
                        .is_some_and(|first| first.origin() != attempt.url().origin())
                {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .pool_idle_timeout(Duration::from_secs(POOL_IDLE_TIMEOUT_SECS))
            .build()
            .expect("failed to build HTTP client");

        Self {
            http_client,
            config,
            credentials_rejected: Mutex::new(HashMap::new()),
            next_request_at: Mutex::new(HashMap::new()),
        }
    }

    async fn wait_for_request_slot(&self, backend: &str) {
        loop {
            let deadline = {
                let mut next_requests = self.next_request_at.lock().unwrap();
                let now = Instant::now();
                let next = next_requests.entry(backend.to_string()).or_insert(now);
                if *next <= now {
                    *next = now + Duration::from_millis(self.config.registry_request_interval_ms);
                    return;
                }
                *next
            };
            sleep_until(deadline).await;
            // Recheck in case another request extended the cooldown.
        }
    }

    fn defer_requests(&self, backend: &str, delay: Duration) {
        let deadline = Instant::now() + delay;
        let mut next_requests = self.next_request_at.lock().unwrap();
        let next = next_requests.entry(backend.to_string()).or_insert(deadline);
        *next = (*next).max(deadline);
    }

    fn parse_retry_after(&self, retry_after: &str) -> Option<Duration> {
        if let Ok(seconds) = retry_after.parse::<u64>() {
            return Some(Duration::from_secs(seconds));
        }

        httpdate::parse_http_date(retry_after)
            .ok()?
            .duration_since(SystemTime::now())
            .ok()
    }

    async fn fetch_with_retry(
        &self,
        request: reqwest::RequestBuilder,
        operation_name: &str,
    ) -> Result<FetchResult> {
        let request = request.build()?;
        let mut attempt = 0;
        let mut delay = Duration::from_secs(INITIAL_RETRY_DELAY_SECS);
        let mut rate_limit_delay = Duration::from_secs(INITIAL_RATE_LIMIT_DELAY_SECS);
        let backend = registry_backend(request.url().as_str())?;
        let operation_name = format!("{operation_name} [{backend}]");

        loop {
            self.wait_for_request_slot(&backend).await;
            // Send the request AND read the body as one retryable unit: a
            // connection dropped while streaming the body (`is_body`) is just as
            // transient as one dropped while sending the request (`is_request`),
            // and reading it here lets both be retried.
            let fetched = async {
                let mut response = self
                    .http_client
                    .execute(
                        request
                            .try_clone()
                            .expect("registry GET requests are cloneable"),
                    )
                    .await
                    .map_err(reqwest::Error::without_url)?;
                let status = response.status();
                let headers = response.headers().clone();
                let mut bytes = Vec::new();
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(reqwest::Error::without_url)?
                {
                    ensure!(
                        chunk.len() <= MAX_PAGE_BYTES - bytes.len(),
                        "Registry response exceeds {MAX_PAGE_BYTES} bytes"
                    );
                    bytes.extend_from_slice(&chunk);
                }
                let body = String::from_utf8(bytes).context("Invalid UTF-8 registry response")?;
                Ok::<_, anyhow::Error>(FetchResult {
                    status,
                    headers,
                    body,
                })
            }
            .await;

            let fetched = match fetched {
                Ok(fetched) => fetched,
                Err(err) => {
                    attempt += 1;

                    // Transient transport failures (connect timeouts, dropped
                    // keep-alive connections) never reached this retry path
                    // before and aborted the whole update run. Retry them with
                    // the same bounded, exponential backoff used for 429s.
                    if !err
                        .downcast_ref::<reqwest::Error>()
                        .is_some_and(is_transient_transport_error)
                        || attempt > MAX_RETRY_ATTEMPTS
                    {
                        return Err(err.context(format!("{operation_name} failed")));
                    }

                    warn!(
                        "{} transient transport error ({}), attempt {}/{}, waiting {:?} before retry",
                        operation_name, err, attempt, MAX_RETRY_ATTEMPTS, delay
                    );

                    sleep(delay).await;
                    delay = delay.saturating_mul(2);
                    continue;
                }
            };

            if fetched.status == StatusCode::TOO_MANY_REQUESTS {
                attempt += 1;

                let wait_duration = if let Some(retry_after) = fetched
                    .headers
                    .get("retry-after")
                    .and_then(|h| h.to_str().ok())
                {
                    self.parse_retry_after(retry_after)
                        .unwrap_or(rate_limit_delay)
                } else {
                    rate_limit_delay
                };

                self.defer_requests(&backend, wait_duration.min(MAX_COOLDOWN));
                ensure!(
                    wait_duration <= MAX_COOLDOWN,
                    "{operation_name} rate limited beyond the maximum cooldown"
                );
                if attempt > MAX_RETRY_ATTEMPTS {
                    return Err(anyhow!(
                        "{} failed: Rate limited (429) after {} retries; backend cooldown {:?}",
                        operation_name,
                        MAX_RETRY_ATTEMPTS,
                        wait_duration
                    ));
                }

                warn!(
                    "{} rate limited (429), retry {}/{}, waiting {:?} before retry",
                    operation_name, attempt, MAX_RETRY_ATTEMPTS, wait_duration
                );

                rate_limit_delay = rate_limit_delay.saturating_mul(2);
            } else {
                return Ok(fetched);
            }
        }
    }

    fn get_registry_config(&self, registry: &str) -> Result<&RegistryConfig> {
        self.config
            .registries
            .get(registry)
            .ok_or_else(|| anyhow!("Unknown registry: {}", registry))
    }

    /// Returns the semver-parseable versions on the page, the raw last tag (the
    /// `last=` cursor for the next page, regardless of whether it parsed as
    /// semver), and the raw number of tags on the page.
    fn parse_v2_response(
        &self,
        response_text: &str,
        repository: &str,
    ) -> Result<(Vec<VersionInfo>, Option<String>, usize)> {
        #[derive(serde::Deserialize)]
        struct Page {
            name: String,
            // The field is required, but several registries use null for no tags.
            #[serde(deserialize_with = "serde::Deserialize::deserialize")]
            tags: Option<Vec<String>>,
        }
        let page: Page =
            serde_json::from_str(response_text).context("Invalid registry tag listing")?;
        ensure!(
            page.name == repository,
            "Registry returned a listing for a different repository"
        );
        let mut tags = page.tags.unwrap_or_default();
        static OCI_TAG: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$").unwrap());
        ensure!(
            tags.iter().all(|tag| OCI_TAG.is_match(tag)),
            "Registry listing contains an invalid tag"
        );
        let count = tags.len();
        let versions = tags
            .iter()
            .filter_map(|tag| VersionInfo::from_tag(tag))
            .collect();
        Ok((versions, tags.pop(), count))
    }

    /// Lists the tags of an image via the registry v2 API, including Docker Hub:
    /// its hub.docker.com JSON API refuses anonymous requests past a 10,000-tag
    /// offset ("pagination offset too large for anonymous requests"), which large
    /// repos such as jellyfin/jellyfin (~13.6k tags) exceed. The v2 endpoint
    /// paginates by cursor instead of offset, so it has no such ceiling, and its
    /// 1000-tag pages need ~10x fewer requests. An incomplete scan is an error.
    pub async fn get_available_versions(&self, image_ref: &ImageRef) -> Result<Vec<VersionInfo>> {
        tokio::time::timeout(SCAN_TIMEOUT, self.list_tags(image_ref))
            .await
            .with_context(|| format!("Registry scan timed out for {image_ref}"))?
    }

    async fn list_tags(&self, image_ref: &ImageRef) -> Result<Vec<VersionInfo>> {
        let registry_config = self.get_registry_config(&image_ref.registry)?;
        let base_url = reqwest::Url::parse(&registry_config.url)?;
        let repo_path = image_ref.repository();

        let mut results = Vec::new();
        let mut last_tag: Option<String> = None;
        let mut next_url: Option<String> = None;
        let mut uses_link_pagination = false;
        let mut bearer_token: Option<String> = None;
        let mut auth_attempts: u32 = 0;
        let mut basic_auth = false;
        let mut tags_scanned: usize = 0;
        let mut scanned_pages = HashSet::new();

        loop {
            let url = if let Some(next) = next_url.take() {
                next
            } else {
                format!(
                    "{}/v2/{repo_path}/tags/list?n={OCI_PAGE_SIZE}{}",
                    registry_config.url.trim_end_matches('/'),
                    if let Some(ref last) = last_tag {
                        format!("&last={last}")
                    } else {
                        String::new()
                    }
                )
            };

            ensure!(
                !scanned_pages.contains(&url),
                "Registry tag pagination repeated a page for {image_ref}"
            );
            ensure!(
                scanned_pages.len() < MAX_PAGES,
                "Registry tag listing exceeded {MAX_PAGES} pages for {image_ref}"
            );

            let mut request = self.http_client.get(&url);
            if basic_auth {
                request = request.basic_auth(
                    registry_config
                        .username
                        .as_deref()
                        .unwrap_or(DEFAULT_AUTH_USERNAME),
                    registry_config.auth_token.as_deref(),
                );
            } else if let Some(token) = &bearer_token {
                request = request.bearer_auth(token);
            }
            let fetched = self
                .fetch_with_retry(request, &format!("Registry v2 tag listing for {image_ref}"))
                .await?;

            let (new_tags, raw_last_tag, raw_count, link_next) =
                if fetched.status == reqwest::StatusCode::UNAUTHORIZED {
                    if auth_attempts >= MAX_AUTH_ATTEMPTS {
                        return Err(anyhow!(
                            "Authentication failed after {} attempts for registry {}",
                            auth_attempts,
                            image_ref.registry
                        ));
                    }
                    let Some(auth_header) = fetched.headers.get("www-authenticate") else {
                        return Err(anyhow!(
                            "Unauthorized request but no WWW-Authenticate header found"
                        ));
                    };
                    let auth_str = auth_header
                        .to_str()
                        .map_err(|e| anyhow!("Invalid WWW-Authenticate header encoding: {}", e))?;
                    ensure!(
                        base_url.scheme() == "https",
                        "Registry authentication requires HTTPS"
                    );
                    let scheme = auth_str.split_ascii_whitespace().next().unwrap_or("");
                    if scheme.eq_ignore_ascii_case("Basic") {
                        ensure!(
                            !basic_auth && registry_config.auth_token.is_some(),
                            "Basic authentication unavailable or rejected for {}",
                            image_ref.registry
                        );
                        basic_auth = true;
                    } else {
                        ensure!(
                            scheme.eq_ignore_ascii_case("Bearer"),
                            "Unsupported registry authentication scheme"
                        );
                        basic_auth = false;
                        bearer_token = Some(
                            self.fetch_registry_v2_token(
                                auth_str,
                                &image_ref.registry,
                                registry_config,
                            )
                            .await?,
                        );
                    }
                    auth_attempts += 1;
                    next_url = Some(url);
                    continue;
                } else if fetched.status.is_success() {
                    let link_next = fetched
                        .headers
                        .get("link")
                        .and_then(|h| h.to_str().ok())
                        .and_then(|h| self.parse_link_header(h));

                    // A page came back, so the current token works: give the next
                    // 401 a fresh re-auth budget. Tokens expire (Docker Hub's last
                    // 5 minutes) and a long scan can outlive one, which must not
                    // exhaust the attempt cap and abandon the listing half-read.
                    auth_attempts = 0;

                    let (tags, raw_last_tag, raw_count) =
                        self.parse_v2_response(&fetched.body, &repo_path)?;
                    (tags, raw_last_tag, raw_count, link_next)
                } else {
                    return Err(anyhow!(
                        "Registry request for {image_ref} failed with status {}",
                        fetched.status
                    ));
                };

            tags_scanned += raw_count;
            // A listing may end exactly at the budget. Read any continuation
            // to distinguish an empty final page from additional tags.
            ensure!(
                tags_scanned <= MAX_TAGS_SCANNED,
                "Exceeded the {MAX_TAGS_SCANNED}-tag scan limit for {image_ref}; tag listing is incomplete"
            );
            results.extend(new_tags);

            // Prefer the registry's continuation URL: its cursor may be opaque
            // (ECR), rather than a tag. Once Link pagination ends, do not invent
            // another cursor. Legacy registries without Link headers need a
            // last-tag cursor only when the requested page was full.
            if let Some(next) = link_next {
                let next = reqwest::Url::parse(&url)?.join(&next)?;
                ensure!(
                    next.origin() == base_url.origin()
                        && next.username().is_empty()
                        && next.password().is_none(),
                    "Registry pagination changed origin or supplied credentials for {image_ref}"
                );
                next_url = Some(next.to_string());
                uses_link_pagination = true;
            } else if uses_link_pagination || raw_count < OCI_PAGE_SIZE {
                break;
            } else if let Some(last) = raw_last_tag {
                last_tag = Some(last);
            } else {
                break;
            }
            scanned_pages.insert(url);
        }

        Ok(results)
    }

    /// Exchanges a `WWW-Authenticate` challenge for a bearer token, using the
    /// registry's configured credentials when it has any.
    ///
    /// A rejected credential falls back to an anonymous token rather than failing
    /// the image: public repositories hand out pull-scoped tokens to anyone, which
    /// is all a tag listing needs. Docker Hub is why this matters — it validates
    /// the basic-auth username, so a `dckr_pat_…` configured without a matching
    /// `username` is refused outright, and without the fallback every Docker Hub
    /// image in the run would fail.
    async fn fetch_registry_v2_token(
        &self,
        auth_str: &str,
        registry: &str,
        registry_config: &RegistryConfig,
    ) -> Result<String> {
        let realm = extract_auth_param(auth_str, "realm")?;
        let service = extract_auth_param(auth_str, "service")?;
        let scope = extract_auth_param(auth_str, "scope")?;

        let mut auth_url = reqwest::Url::parse(&realm)?;
        validate_auth_realm(registry_config, &auth_url)?;
        auth_url
            .query_pairs_mut()
            .extend_pairs([("service", &service), ("scope", &scope)]);
        let auth_url = auth_url.as_str();

        let credentials = registry_config
            .auth_token
            .as_ref()
            .filter(|_| !self.has_rejected_credentials(registry))
            .map(|token| {
                (
                    registry_config
                        .username
                        .as_deref()
                        .unwrap_or(DEFAULT_AUTH_USERNAME)
                        .to_string(),
                    token.clone(),
                )
            });

        if credentials.is_none() {
            return self.request_registry_v2_token(auth_url, None).await;
        }

        match self.request_registry_v2_token(auth_url, credentials).await {
            Ok(token) => Ok(token),
            Err(e) if e.downcast_ref::<CredentialsRejected>().is_some() => {
                warn!("Credentials rejected by {registry}, temporarily using anonymous tokens");
                self.credentials_rejected
                    .lock()
                    .unwrap()
                    .insert(registry.to_string(), Instant::now() + CREDENTIAL_RECHECK);
                self.request_registry_v2_token(auth_url, None).await
            }
            Err(e) => Err(e),
        }
    }

    fn has_rejected_credentials(&self, registry: &str) -> bool {
        self.credentials_rejected
            .lock()
            .expect("credentials_rejected mutex poisoned")
            .get(registry)
            .is_some_and(|until| *until > Instant::now())
    }

    /// Requests a bearer token from a token endpoint, anonymously when
    /// `credentials` is `None`.
    async fn request_registry_v2_token(
        &self,
        auth_url: &str,
        credentials: Option<(String, String)>,
    ) -> Result<String> {
        let mut request = self.http_client.get(auth_url);
        if let Some((username, token)) = &credentials {
            request = request.basic_auth(username, Some(token));
        }
        let token_response = self
            .fetch_with_retry(request, "Registry auth token request")
            .await?;

        if credentials.is_some() && token_response.status == StatusCode::UNAUTHORIZED {
            return Err(CredentialsRejected.into());
        }
        if !token_response.status.is_success() {
            return Err(anyhow!("Failed to get token: {}", token_response.status));
        }

        let token_json: serde_json::Value = serde_json::from_str(&token_response.body)
            .map_err(|e| anyhow!("Failed to parse auth token response: {}", e))?;

        if let Some(registry_token) = ["token", "access_token"].iter().find_map(|k| {
            token_json
                .get(k)
                .and_then(|t| t.as_str())
                .filter(|s| !s.is_empty())
        }) {
            return Ok(registry_token.to_string());
        }

        Err(anyhow!("Auth response missing token or access_token"))
    }

    fn parse_link_header(&self, link_header: &str) -> Option<String> {
        for link in link_header.split(',') {
            let parts: Vec<&str> = link.trim().split(';').collect();
            if parts.len() >= 2 {
                let url = parts[0].trim();
                if url.starts_with('<') && url.ends_with('>') {
                    let url = &url[1..url.len() - 1];
                    for param in &parts[1..] {
                        let param = param.trim();
                        if param == "rel=\"next\"" || param == "rel=next" {
                            return Some(url.to_string());
                        }
                    }
                }
            }
        }
        None
    }
}

#[derive(Debug)]
struct CredentialsRejected;
impl std::fmt::Display for CredentialsRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Registry credentials rejected")
    }
}
impl std::error::Error for CredentialsRejected {}

fn validate_auth_realm(config: &RegistryConfig, realm: &reqwest::Url) -> Result<()> {
    ensure!(
        realm.scheme() == "https" && realm.username().is_empty() && realm.password().is_none(),
        "Registry token realm requires HTTPS without embedded credentials"
    );
    let registry = reqwest::Url::parse(&config.url)?
        .origin()
        .ascii_serialization();
    let origin = realm.origin().ascii_serialization();
    let builtin = matches!(
        (registry.as_str(), origin.as_str()),
        ("https://registry-1.docker.io", "https://auth.docker.io")
            | ("https://registry.gitlab.com", "https://gitlab.com")
            | ("https://lscr.io", "https://ghcr.io")
    );
    ensure!(
        origin == registry
            || builtin
            || config
                .trusted_auth_origins
                .iter()
                .any(|s| s.trim_end_matches('/') == origin),
        "Untrusted registry authentication origin {origin}"
    );
    Ok(())
}

/// LinuxServer's gateway and GHCR serve the same image backend. Keep their
/// request budget together even when compose files use both image prefixes.
fn registry_backend(request_url: &str) -> Result<String> {
    let url = reqwest::Url::parse(request_url)?;
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("Registry URL has no host"))?;
    let host = if host == "lscr.io" { "ghcr.io" } else { host };
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

static AUTH_PARAM_REGEX: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r#"(\w+)="([^"]+)""#).unwrap());

// reqwest can report a truncated body as a decoding error even for plain JSON.
fn is_transient_transport_error(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_timeout() || err.is_request() || err.is_body() || err.is_decode()
}

fn extract_auth_param(auth_str: &str, param: &str) -> Result<String> {
    for caps in AUTH_PARAM_REGEX.captures_iter(auth_str) {
        if caps.get(1).map(|m| m.as_str()) == Some(param) {
            return Ok(caps[2].to_string());
        }
    }
    Err(anyhow!(
        "Missing '{param}' in registry authentication challenge"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub(super) fn response(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        )
    }

    pub(super) async fn mock_registry(
        responses: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let len = stream.read(&mut buf).await.unwrap();
                    assert_ne!(len, 0, "connection closed before request headers");
                    request.extend_from_slice(&buf[..len]);
                }
                requests.push(String::from_utf8(request).unwrap());
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        (url, server)
    }

    pub(super) fn client_for_mock(url: &str, interval_ms: u64) -> Client {
        let mut config = Config {
            registry_request_interval_ms: interval_ms,
            ..Config::default()
        };
        config.registries.insert(
            "test.registry".to_string(),
            RegistryConfig {
                trusted_auth_origins: vec![],
                url: url.to_string(),
                auth_token: None,
                username: None,
            },
        );
        Client::new(config)
    }

    #[tokio::test(start_paused = true)]
    async fn test_backend_pacing_shares_lscr_budget_and_isolates_other_registries() {
        let client = Client::new(Config::default());
        let lscr = registry_backend("https://lscr.io/v2/linuxserver/prowlarr/tags/list").unwrap();
        let ghcr = registry_backend("https://ghcr.io/token?scope=repository:x:pull").unwrap();
        let docker =
            registry_backend("https://registry-1.docker.io/v2/library/nginx/tags/list").unwrap();
        let start = Instant::now();
        client.wait_for_request_slot(&lscr).await;
        client.wait_for_request_slot(&docker).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        client.wait_for_request_slot(&ghcr).await;
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        client.wait_for_request_slot(&lscr).await;
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn test_cooldown_survives_disabled_pacing_and_cannot_be_shortened() {
        let client = client_for_mock("http://localhost", 0);
        let start = Instant::now();
        client.defer_requests("ghcr.io", Duration::from_secs(40));
        client.defer_requests("ghcr.io", Duration::from_secs(5));
        client.wait_for_request_slot("docker.io").await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        client.wait_for_request_slot("ghcr.io").await;
        assert_eq!(start.elapsed(), Duration::from_secs(40));
        client.wait_for_request_slot("ghcr.io").await;
        assert_eq!(start.elapsed(), Duration::from_secs(40));
    }

    #[tokio::test]
    async fn test_pacing_covers_authentication_and_tag_pages() {
        let (url, server) = mock_registry(vec![
            response("200 OK", "", r#"{"token":"test-token"}"#),
            response(
                "200 OK",
                "Link: </v2/org/app/tags/list?n=1000&last=1.0.0>; rel=\"next\"\r\n",
                r#"{"name":"org/app","tags":["1.0.0"]}"#,
            ),
            response("200 OK", "", r#"{"name":"org/app","tags":["1.0.1"]}"#),
        ])
        .await;
        let client = client_for_mock(&url, 100);
        let start = Instant::now();
        client
            .request_registry_v2_token(&format!("{url}/token"), None)
            .await
            .unwrap();
        let image = ImageRef::parse("test.registry/org/app:1.0.0").unwrap();
        let versions = client.get_available_versions(&image).await.unwrap();
        let tags: Vec<_> = versions.iter().map(|v| v.original.as_str()).collect();
        assert_eq!(tags, vec!["1.0.0", "1.0.1"]);
        assert!(start.elapsed() >= Duration::from_millis(200));
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].starts_with("GET /token "));
        assert!(requests[2].contains("last=1.0.0"));
    }

    #[tokio::test]
    async fn test_short_tag_page_without_link_is_terminal() {
        let (url, server) = mock_registry(vec![response(
            "200 OK",
            "",
            r#"{"name":"org/app","tags":["1.0.0","1.0.1"]}"#,
        )])
        .await;
        let client = client_for_mock(&url, 0);
        let image = ImageRef::parse("test.registry/org/app:1.0.0").unwrap();
        let versions = client.get_available_versions(&image).await.unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_opaque_link_cursor_stops_when_link_is_absent() {
        let full_page: Vec<_> = (0..OCI_PAGE_SIZE).map(|i| format!("2.0.{i}")).collect();
        let body = serde_json::json!({"name":"org/app","tags": full_page}).to_string();
        let (url, server) = mock_registry(vec![
            response(
                "200 OK",
                "Link: </v2/org/app/tags/list?n=1000&last=opaque%2Bcursor%3D>; rel=\"next\"\r\n",
                r#"{"name":"org/app","tags":["1.0.0"]}"#,
            ),
            response("200 OK", "", &body),
        ])
        .await;
        let client = client_for_mock(&url, 0);
        let image = ImageRef::parse("test.registry/org/app:1.0.0").unwrap();
        let versions = client.get_available_versions(&image).await.unwrap();
        assert_eq!(versions.len(), OCI_PAGE_SIZE + 1);
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1].starts_with("GET /v2/org/app/tags/list?n=1000&last=opaque%2Bcursor%3D ")
        );
    }

    #[tokio::test]
    async fn test_full_legacy_page_uses_last_raw_tag_as_cursor() {
        let mut full_page: Vec<_> = (0..OCI_PAGE_SIZE - 1).map(|i| format!("1.0.{i}")).collect();
        full_page.push("nightly".to_string());
        let body = serde_json::json!({"name":"org/app","tags": full_page}).to_string();
        let (url, server) = mock_registry(vec![
            response("200 OK", "", &body),
            response("200 OK", "", r#"{"name":"org/app","tags":["2.0.0"]}"#),
        ])
        .await;
        let client = client_for_mock(&url, 0);
        let image = ImageRef::parse("test.registry/org/app:1.0.0").unwrap();
        let versions = client.get_available_versions(&image).await.unwrap();
        assert_eq!(versions.len(), OCI_PAGE_SIZE);
        assert_eq!(versions.last().unwrap().original, "2.0.0");
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("&last=nightly "));
    }

    #[tokio::test]
    async fn test_tag_scan_accepts_a_complete_listing_at_the_limit() {
        for total_tags in [MAX_TAGS_SCANNED, MAX_TAGS_SCANNED + 1] {
            let responses = (0..total_tags)
                .step_by(OCI_PAGE_SIZE)
                .map(|start| {
                    let end = (start + OCI_PAGE_SIZE).min(total_tags);
                    let tags: Vec<_> = (start..end)
                        .map(|index| {
                            if index == total_tags - 1 {
                                "2.0.0".to_string()
                            } else {
                                format!("nightly-{index}")
                            }
                        })
                        .collect();
                    let link = if end < total_tags {
                        format!("Link: <?n={OCI_PAGE_SIZE}&last={end}>; rel=next\r\n")
                    } else {
                        String::new()
                    };
                    response(
                        "200 OK",
                        &link,
                        &serde_json::json!({"name":"org/app","tags": tags}).to_string(),
                    )
                })
                .collect();
            let (url, server) = mock_registry(responses).await;
            let client = client_for_mock(&url, 0);
            let image = ImageRef::parse("test.registry/org/app:1.0.0").unwrap();
            let result = client.get_available_versions(&image).await;

            if total_tags == MAX_TAGS_SCANNED {
                let versions = result.unwrap();
                assert_eq!(versions.len(), 1);
                assert_eq!(versions[0].original, "2.0.0");
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("tag scan limit"), "{error}");
                assert!(error.contains(&image.to_string()), "{error}");
            }
            assert_eq!(
                server.await.unwrap().len(),
                total_tags.div_ceil(OCI_PAGE_SIZE)
            );
        }
    }

    #[tokio::test]
    async fn test_tag_scan_errors_when_pagination_repeats_a_page() {
        let (url, server) = mock_registry(vec![
            response(
                "200 OK",
                "Link: <?n=1000&last=1>; rel=next\r\n",
                r#"{"name":"org/app","tags":["1.0.0"]}"#,
            ),
            response(
                "200 OK",
                "Link: <?n=1000>; rel=next\r\n",
                r#"{"name":"org/app","tags":["2.0.0"]}"#,
            ),
        ])
        .await;
        let client = client_for_mock(&url, 0);
        let image = ImageRef::parse("test.registry/org/app:1.0.0").unwrap();
        let error = client.get_available_versions(&image).await.unwrap_err();
        assert!(
            error.to_string().contains("pagination repeated a page"),
            "{error}"
        );
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_exhausted_retries_preserve_cooldown_for_next_image() {
        let mut responses = vec![
            response("429 Too Many Requests", "Retry-After: 0\r\n", "{}");
            MAX_RETRY_ATTEMPTS as usize
        ];
        responses.push(response(
            "429 Too Many Requests",
            "Retry-After: 1\r\n",
            "{}",
        ));
        responses.push(response("200 OK", "", r#"{"name":"org/other","tags":[]}"#));
        let (url, server) = mock_registry(responses).await;
        let client = client_for_mock(&url, 0);
        let image = ImageRef::parse("test.registry/org/app:1.0.0").unwrap();
        let error = client.get_available_versions(&image).await.unwrap_err();
        let error = error.to_string();
        assert!(error.contains("test.registry/org/app:1.0.0"), "{error}");
        assert!(error.contains("after 5 retries"), "{error}");
        assert!(error.contains("backend cooldown 1s"), "{error}");
        let next_image = ImageRef::parse("test.registry/org/other:2.0.0").unwrap();
        let start = Instant::now();
        client.get_available_versions(&next_image).await.unwrap();
        assert!(start.elapsed() >= Duration::from_millis(950));
        assert_eq!(server.await.unwrap().len(), 7);
    }

    #[tokio::test]
    async fn test_rate_limit_without_retry_after_waits_before_retrying() {
        let (url, server) = mock_registry(vec![
            response("429 Too Many Requests", "", "{}"),
            response("200 OK", "", r#"{"name":"org/app","tags":[]}"#),
        ])
        .await;
        let client = client_for_mock(&url, 0);
        let image = ImageRef::parse("test.registry/org/app:1.0.0").unwrap();
        let start = Instant::now();
        client.get_available_versions(&image).await.unwrap();
        assert!(start.elapsed() >= Duration::from_secs(INITIAL_RATE_LIMIT_DELAY_SECS));
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[test]
    fn test_retry_after_accepts_seconds_and_http_dates() {
        let client = Client::new(Config::default());
        assert_eq!(
            client.parse_retry_after("45"),
            Some(Duration::from_secs(45))
        );
        assert_eq!(client.parse_retry_after("0"), Some(Duration::ZERO));
        assert_eq!(client.parse_retry_after("invalid"), None);
        let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(60));
        let delay = client.parse_retry_after(&date).unwrap();
        assert!(delay >= Duration::from_secs(58) && delay <= Duration::from_secs(60));
    }

    #[test]
    fn test_image_ref_parsing() {
        let test_cases = vec![
            ("nginx:1.21.0", "docker.io", None, "nginx", "1.21.0"),
            (
                "ubuntu/nginx:1.21.0",
                "docker.io",
                Some("ubuntu"),
                "nginx",
                "1.21.0",
            ),
            (
                "ghcr.io/user/app:v1.0.0",
                "ghcr.io",
                Some("user"),
                "app",
                "v1.0.0",
            ),
            (
                "localhost:5000/myapp:latest",
                "localhost:5000",
                None,
                "myapp",
                "latest",
            ),
            (
                "ghcr.io/schmelczer/fizika/fizika-admin:latest",
                "ghcr.io",
                Some("schmelczer/fizika"),
                "fizika-admin",
                "latest",
            ),
            (
                "registry.example.com/org/team/project/image:v2.0.0",
                "registry.example.com",
                Some("org/team/project"),
                "image",
                "v2.0.0",
            ),
        ];

        for (input, expected_registry, expected_namespace, expected_name, expected_tag) in
            test_cases
        {
            let image_ref = ImageRef::parse(input).unwrap();
            assert_eq!(
                image_ref.registry, expected_registry,
                "Registry mismatch for {}",
                input
            );
            assert_eq!(
                image_ref.namespace,
                expected_namespace.map(String::from),
                "Namespace mismatch for {}",
                input
            );
            assert_eq!(image_ref.name, expected_name, "Name mismatch for {}", input);
            assert_eq!(image_ref.tag, expected_tag, "Tag mismatch for {}", input);
        }
    }

    #[test]
    fn test_repository_path_building() {
        // Official Docker Hub image (no namespace)
        let image_ref = ImageRef {
            registry: "docker.io".to_string(),
            namespace: None,
            name: "nginx".to_string(),
            tag: "latest".to_string(),
        };
        assert_eq!(image_ref.repository(), "library/nginx");

        // Docker Hub with namespace
        let image_ref = ImageRef {
            registry: "docker.io".to_string(),
            namespace: Some("bitnami".to_string()),
            name: "nginx".to_string(),
            tag: "latest".to_string(),
        };
        assert_eq!(image_ref.repository(), "bitnami/nginx");

        // Custom registry
        let image_ref = ImageRef {
            registry: "ghcr.io".to_string(),
            namespace: Some("user".to_string()),
            name: "app".to_string(),
            tag: "v1.0.0".to_string(),
        };
        assert_eq!(image_ref.repository(), "user/app");
    }

    #[tokio::test]
    async fn test_connect_failure_is_transient() {
        // 192.0.2.1 is TEST-NET-1 (RFC 5737): guaranteed non-routable, so the
        // connect attempt fails (timeout or unreachable). Either way it must be
        // classified as a transient transport error so it gets retried.
        let client = HttpClient::builder()
            .connect_timeout(Duration::from_millis(50))
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();

        let err = client
            .get("http://192.0.2.1:9/")
            .send()
            .await
            .expect_err("connecting to a non-routable address must fail");

        assert!(
            is_transient_transport_error(&err),
            "connect failure should be retryable, got: {err:?}"
        );
    }

    #[test]
    fn test_parse_v2_response_reports_raw_cursor_and_count() {
        let client = Client::new(Config::default());

        // Mixed semver and non-semver tags. The raw cursor must be the literal
        // last tag (even though it is not semver) so pagination advances past it,
        // and the raw count must include every tag for the scan budget.
        let body =
            r#"{"name":"linuxserver/radarr","tags":["6.1.0","6.1.1","latest","amd64-nightly"]}"#;
        let (versions, raw_last_tag, raw_count) = client
            .parse_v2_response(body, "linuxserver/radarr")
            .unwrap();

        assert_eq!(raw_count, 4);
        assert_eq!(raw_last_tag.as_deref(), Some("amd64-nightly"));
        let parsed: Vec<_> = versions.iter().map(|v| v.original.as_str()).collect();
        assert_eq!(parsed, vec!["6.1.0", "6.1.1"]);
    }

    #[test]
    fn test_parse_v2_response_handles_empty_and_null_tags() {
        let client = Client::new(Config::default());

        for body in [r#"{"name":"x","tags":[]}"#, r#"{"name":"x","tags":null}"#] {
            let (versions, raw_last_tag, raw_count) = client.parse_v2_response(body, "x").unwrap();
            assert!(versions.is_empty());
            assert_eq!(raw_last_tag, None);
            assert_eq!(raw_count, 0, "body {body} should yield zero raw tags");
        }
    }

    #[test]
    fn test_parse_link_header() {
        let config = Config::default();
        let client = Client::new(config);

        // Test standard Link header with next rel
        let link_header = r#"<https://registry.example.com/v2/repo/tags/list?n=100&last=tag99>; rel="next", <https://registry.example.com/v2/repo/tags/list?n=100&last=tag999>; rel="last""#;
        let next_url = client.parse_link_header(link_header);
        assert_eq!(
            next_url,
            Some("https://registry.example.com/v2/repo/tags/list?n=100&last=tag99".to_string())
        );

        // Test Link header without quotes around rel value
        let link_header =
            r#"<https://registry.example.com/v2/repo/tags/list?n=100&last=tag99>; rel=next"#;
        let next_url = client.parse_link_header(link_header);
        assert_eq!(
            next_url,
            Some("https://registry.example.com/v2/repo/tags/list?n=100&last=tag99".to_string())
        );

        // Test Link header with no next relation
        let link_header = r#"<https://registry.example.com/v2/repo/tags/list?n=100&last=tag1>; rel="prev", <https://registry.example.com/v2/repo/tags/list?n=100&last=tag999>; rel="last""#;
        let next_url = client.parse_link_header(link_header);
        assert_eq!(next_url, None);

        // Test empty Link header
        let next_url = client.parse_link_header("");
        assert_eq!(next_url, None);

        // Test malformed Link header
        let link_header = "not-a-valid-link-header";
        let next_url = client.parse_link_header(link_header);
        assert_eq!(next_url, None);
    }
}

#[cfg(test)]
mod regression_tests {
    use super::tests::{client_for_mock, mock_registry, response};
    use super::*;

    #[test]
    fn token_realms_require_a_trusted_https_origin() {
        let mut config = Config::default().registries.remove("docker.io").unwrap();
        let valid = |config: &RegistryConfig, s| {
            validate_auth_realm(config, &reqwest::Url::parse(s).unwrap()).is_ok()
        };
        assert!(valid(&config, "https://auth.docker.io/token"));
        assert!(!valid(&config, "http://auth.docker.io/token"));
        assert!(!valid(&config, "https://auth.docker.io:8443/token"));
        config.url = "https://mirror.example".into();
        assert!(!valid(&config, "https://auth.docker.io/token"));
        config
            .trusted_auth_origins
            .push("https://issuer.example".into());
        assert!(valid(&config, "https://issuer.example/token"));
    }

    #[tokio::test]
    async fn validates_pages_before_following_continuations() {
        let (url, server) = mock_registry(vec![response(
            "200 OK",
            "Link: <https://other.invalid/page>; rel=next\r\n",
            r#"{"name":"org/app","tags":["1.0"]}"#,
        )])
        .await;
        let client = client_for_mock(&url, 0);
        let image = ImageRef::parse("test.registry/org/app:1.0").unwrap();
        assert!(client
            .get_available_versions(&image)
            .await
            .unwrap_err()
            .to_string()
            .contains("origin"));
        assert_eq!(server.await.unwrap().len(), 1);
        for body in [
            r#"{"unexpected":true}"#,
            r#"{"name":"org/app"}"#,
            r#"{"name":"org/app","tags":[1]}"#,
            r#"{"name":"other","tags":[]}"#,
        ] {
            assert!(client.parse_v2_response(body, "org/app").is_err());
        }
    }

    #[tokio::test]
    async fn retries_incomplete_bodies_and_bounds_rate_limit_delays() {
        let (url, server) = mock_registry(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 50\r\nConnection: close\r\n\r\n{".into(),
            response("200 OK", "", r#"{"name":"org/app","tags":["2.0"]}"#),
            response(
                "429 Too Many Requests",
                "Retry-After: 18446744073709551615\r\n",
                "",
            ),
        ])
        .await;
        let client = client_for_mock(&url, 0);
        let image = ImageRef::parse("test.registry/org/app:1.0").unwrap();
        assert_eq!(
            client.get_available_versions(&image).await.unwrap()[0].original,
            "2.0"
        );
        assert!(client
            .get_available_versions(&image)
            .await
            .unwrap_err()
            .to_string()
            .contains("maximum cooldown"));
        assert_eq!(server.await.unwrap().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_credentials_expire() {
        let client = Client::new(Config::default());
        client
            .credentials_rejected
            .lock()
            .unwrap()
            .insert("test".into(), Instant::now() + CREDENTIAL_RECHECK);
        assert!(client.has_rejected_credentials("test"));
        tokio::time::advance(CREDENTIAL_RECHECK).await;
        assert!(!client.has_rejected_credentials("test"));
    }
}
