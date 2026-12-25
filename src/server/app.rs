use anyhow::{Context, Result, bail};
use hmac::{Hmac, KeyInit, Mac};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex, Weak},
    time::{Duration, Instant},
};

/// An app JWT is issued 60 s in the past and expires 9 min ahead.
const JWT_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// Reuse an app JWT for up to 8 minutes (leaving 1 minute safety margin).
const JWT_CACHE_TTL: Duration = Duration::from_secs(8 * 60);
/// GitHub installation access tokens expire after one hour.
pub const INSTALLATION_TOKEN_LIFETIME: Duration = Duration::from_secs(3600);
/// Reuse cached installation tokens for at most 50 minutes.
const TOKEN_CACHE_MAX_TTL: Duration = Duration::from_secs(50 * 60);
/// Refresh cached installation tokens at least 2 minutes before expiry.
const TOKEN_CACHE_MARGIN: Duration = Duration::from_secs(120);

#[derive(Clone, Serialize, Deserialize)]
pub struct App {
    pub id: u64,
    pub slug: String,
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub name: String,
    pub pem: String,
    pub webhook_secret: String,
    pub owner: String,
    pub html_url: String,
}

impl App {
    pub fn from_conversion(v: &Value) -> Result<Self> {
        let string = |key: &str| -> Result<String> {
            Ok(v[key]
                .as_str()
                .with_context(|| format!("app response missing {key}"))?
                .into())
        };
        let app = Self {
            id: v["id"].as_u64().context("app response missing id")?,
            slug: string("slug")?,
            client_id: string("client_id")?,
            client_secret: string("client_secret")?,
            name: v["name"].as_str().unwrap_or("Revera").into(),
            pem: string("pem")?,
            webhook_secret: string("webhook_secret")?,
            owner: v["owner"]["login"]
                .as_str()
                .context("app response missing owner")?
                .into(),
            html_url: string("html_url")?,
        };
        app.register_secrets();
        app.jwt()?;
        Ok(app)
    }

    pub fn register_secrets(&self) {
        crate::redact::register(&self.pem);
        crate::redact::register(&self.webhook_secret);
        crate::redact::register(&self.client_secret);
    }

    pub fn jwt(&self) -> Result<String> {
        let key = EncodingKey::from_rsa_pem(self.pem.as_bytes())?;
        encode_jwt(self.id, &key)
    }
}

fn encode_jwt(app_id: u64, key: &EncodingKey) -> Result<String> {
    let now = crate::timeutil::now_unix();
    let jwt = jsonwebtoken::encode(
        &Header::new(Algorithm::RS256),
        &json!({"iat": now - 60, "exp": now + 9 * 60, "iss": app_id.to_string()}),
        key,
    )?;
    crate::redact::register_expiring(&jwt, JWT_LIFETIME);
    Ok(jwt)
}

pub fn signature_valid(secret: &str, body: &[u8], header: &str) -> bool {
    let Some(signature) = header
        .strip_prefix("sha256=")
        .and_then(|s| hex::decode(s).ok())
    else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key");
    mac.update(body);
    mac.verify_slice(&signature).is_ok()
}

pub fn token_matches(expected: &str, actual: &str) -> bool {
    // Compare fixed-size MACs rather than branching on token bytes or length.
    let mut mac =
        Hmac::<Sha256>::new_from_slice(expected.as_bytes()).expect("HMAC accepts any key");
    mac.update(b"revera setup");
    let signature = mac.finalize().into_bytes();
    let mut other =
        Hmac::<Sha256>::new_from_slice(actual.as_bytes()).expect("HMAC accepts any key");
    other.update(b"revera setup");
    other.verify_slice(&signature).is_ok()
}

pub fn manifest(public_url: &str, name: &str, public: bool, publish_fixes: bool) -> Value {
    json!({
        "name": name, "public": public, "url": "https://github.com/VeraTools/revera",
        "hook_attributes": {"url": format!("{public_url}/webhook")},
        "redirect_url": format!("{public_url}/setup/callback"),
        "setup_url": format!("{public_url}/repositories"),
        "setup_on_update": true,
        "callback_urls": [format!("{public_url}/auth/callback")],
        "default_permissions": {
            "contents": if publish_fixes { "write" } else { "read" },
            "pull_requests": "write", "checks": "write", "metadata": "read",
            "issues": "read"
        },
        "default_events": ["pull_request", "push", "check_run", "issue_comment"]
    })
}

type JwtCache = StdMutex<HashMap<(u64, [u8; 32]), (Arc<EncodingKey>, String, Instant)>>;
type TokenCacheKey = (u64, u64, Option<u64>, u8);
type TokenCache = StdMutex<HashMap<TokenCacheKey, (String, Instant)>>;
type TokenInflight = StdMutex<HashMap<TokenCacheKey, Weak<TokenFlight>>>;

/// One installation-token mint at a time per cache key. Callers that queued
/// behind a failed attempt share its outcome instead of re-posting one by one;
/// a caller arriving after the attempt finished mints again, so failures are
/// never cached.
#[derive(Default)]
struct TokenFlight {
    /// Bumped (under `failure`) when an attempt finishes.
    attempts: std::sync::atomic::AtomicU64,
    failure: tokio::sync::Mutex<Option<MintFailure>>,
}

/// A mint error waiters can rebuild: `ApiStatus` keeps its type for callers
/// that downcast it; anything else keeps its rendered message.
enum MintFailure {
    Status(reqwest::StatusCode, bool),
    Other(String),
}

impl MintFailure {
    fn capture(error: &anyhow::Error) -> Self {
        match error.downcast_ref::<ApiStatus>() {
            Some(status) if error.chain().count() == 1 => Self::Status(status.0, status.1),
            _ => Self::Other(format!("{error:#}")),
        }
    }

    fn error(&self) -> anyhow::Error {
        match self {
            Self::Status(status, limited) => ApiStatus(*status, *limited).into(),
            Self::Other(message) => anyhow::anyhow!("{message}"),
        }
    }
}

#[derive(Clone)]
pub struct Api {
    base: String,
    http: reqwest::Client,
    oauth_url: String,
    jwt_cache: Arc<JwtCache>,
    token_cache: Arc<TokenCache>,
    token_inflight: Arc<TokenInflight>,
}

#[derive(Clone, Copy)]
pub enum Permissions {
    Checks,
    Review,
    Index,
    ReadPulls,
    Comments,
    Fix,
    FixWorkflows,
}

impl Permissions {
    fn tag(self) -> u8 {
        match self {
            Self::Checks => 1,
            Self::Review => 2,
            Self::Index => 3,
            Self::ReadPulls => 4,
            Self::Comments => 5,
            Self::Fix => 6,
            Self::FixWorkflows => 7,
        }
    }
}

#[derive(Debug)]
pub struct ApiStatus(pub reqwest::StatusCode, bool);

impl ApiStatus {
    pub fn denied(&self) -> bool {
        self.0 == reqwest::StatusCode::NOT_FOUND
            || (self.0 == reqwest::StatusCode::FORBIDDEN && !self.1)
    }
}

impl std::fmt::Display for ApiStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GitHub API returned HTTP {}", self.0.as_u16())
    }
}
impl std::error::Error for ApiStatus {}

impl Api {
    pub fn base(&self) -> &str {
        &self.base
    }
    /// Anonymous, read-only external metadata path. It cannot mint tokens or write.
    pub async fn public_get(&self, path: &str, etag: Option<&str>) -> Result<reqwest::Response> {
        let mut request = self
            .http
            .get(format!("{}{path}", self.base))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(etag) = etag {
            request = request.header("If-None-Match", etag);
        }
        Ok(request.send().await?)
    }

    pub async fn oauth_token(&self, app: &App, code: &str, redirect: &str) -> Result<String> {
        let response = self
            .http
            .post(&self.oauth_url)
            .header("Accept", "application/json")
            .json(&json!({
                "client_id": app.client_id, "client_secret": app.client_secret,
                "code": code, "redirect_uri": redirect
            }))
            .send()
            .await?;
        if !response.status().is_success() {
            bail!("GitHub OAuth exchange failed");
        }
        let value: Value = response.json().await?;
        let token = value["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("GitHub OAuth did not return a token")?;
        Ok(token.into())
    }
    pub fn new(base: String) -> Result<Self> {
        Ok(Self {
            oauth_url: "https://github.com/login/oauth/access_token".into(),
            base: base.trim_end_matches('/').into(),
            http: crate::tls::with_bundled_roots(reqwest::Client::builder())
                .timeout(Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!("revera/", env!("CARGO_PKG_VERSION")))
                .build()?,
            jwt_cache: Arc::new(StdMutex::new(HashMap::new())),
            token_cache: Arc::new(StdMutex::new(HashMap::new())),
            token_inflight: Arc::new(StdMutex::new(HashMap::new())),
        })
    }

    fn evict_token(&self, token: &str) {
        if token.is_empty() {
            return;
        }
        self.token_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, (cached, _)| cached != token);
        self.jwt_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, (_, cached, _)| cached != token);
    }

    pub fn jwt_for(&self, app: &App) -> Result<String> {
        let pem_hash: [u8; 32] = Sha256::digest(app.pem.as_bytes()).into();
        let cache_key = (app.id, pem_hash);
        let now_instant = Instant::now();
        let existing_key = {
            let cache = self
                .jwt_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match cache.get(&cache_key) {
                Some((_, jwt, expires_at)) if now_instant < *expires_at => {
                    return Ok(jwt.clone());
                }
                Some((encoding_key, _, _)) => Some(encoding_key.clone()),
                None => None,
            }
        };
        let encoding_key = match existing_key {
            Some(key) => key,
            None => Arc::new(EncodingKey::from_rsa_pem(app.pem.as_bytes())?),
        };
        let fresh = encode_jwt(app.id, &encoding_key)?;
        let mut cache = self
            .jwt_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= 16 {
            cache.retain(|_, (_, _, exp)| now_instant < *exp);
        }
        cache.insert(
            cache_key,
            (encoding_key, fresh.clone(), now_instant + JWT_CACHE_TTL),
        );
        Ok(fresh)
    }

    #[cfg(test)]
    pub fn with_oauth_url(mut self, url: String) -> Self {
        self.oauth_url = url;
        self
    }

    pub async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let mut response = request.send().await?;
        if !response.status().is_success() {
            // Conversion and token responses may contain credentials; do not echo bodies.
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED {
                self.evict_token(token);
            }
            let mut rate_limited = response.headers().contains_key("retry-after")
                || response
                    .headers()
                    .get("x-ratelimit-remaining")
                    .is_some_and(|v| v == "0");
            if status == reqwest::StatusCode::FORBIDDEN && !rate_limited {
                let mut body = Vec::new();
                while let Some(chunk) = response.chunk().await? {
                    let remaining = 64 * 1024 - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                    if body.len() == 64 * 1024 {
                        break;
                    }
                }
                rate_limited = String::from_utf8_lossy(&body)
                    .to_ascii_lowercase()
                    .contains("rate limit");
            }
            return Err(ApiStatus(status, rate_limited).into());
        }
        Ok(response.json().await?)
    }

    /// Bounded raw GitHub blob prefix; do not download whole skills for metadata.
    pub async fn blob_prefix(&self, path: &str, token: &str, max_bytes: usize) -> Result<Vec<u8>> {
        let mut response = self
            .http
            .get(format!("{}{path}", self.base))
            .header("Accept", "application/vnd.github.raw+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .bearer_auth(token)
            .send()
            .await?;
        if !response.status().is_success() {
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                self.evict_token(token);
            }
            let limited = response.headers().contains_key("retry-after")
                || response
                    .headers()
                    .get("x-ratelimit-remaining")
                    .is_some_and(|v| v == "0");
            return Err(ApiStatus(response.status(), limited).into());
        }
        let mut bytes = Vec::new();
        while bytes.len() < max_bytes {
            let Some(chunk) = response.chunk().await? else {
                break;
            };
            bytes.extend_from_slice(&chunk[..chunk.len().min(max_bytes - bytes.len())]);
        }
        Ok(bytes)
    }

    pub async fn list(&self, path: &str, token: &str, field: Option<&str>) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        for page in 1..=50 {
            let separator = if path.contains('?') { '&' } else { '?' };
            let response = self
                .request(
                    reqwest::Method::GET,
                    &format!("{path}{separator}per_page=100&page={page}"),
                    token,
                    None,
                )
                .await?;
            let values = field
                .map_or(&response, |f| &response[f])
                .as_array()
                .context("GitHub list response is not an array")?;
            items.extend(values.iter().cloned());
            if values.len() < 100 {
                return Ok(items);
            }
        }
        bail!("GitHub pagination exceeds 5000 items")
    }

    fn cached_token(&self, cache_key: &TokenCacheKey) -> Option<String> {
        let now_instant = Instant::now();
        let cache = self
            .token_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache
            .get(cache_key)
            .filter(|(_, expires_at)| now_instant < *expires_at)
            .map(|(token, _)| token.clone())
    }

    pub async fn installation_token(
        &self,
        app: &App,
        installation: u64,
        repo: Option<u64>,
        permissions: Permissions,
    ) -> Result<String> {
        let cache_key = (app.id, installation, repo, permissions.tag());
        if let Some(token) = self.cached_token(&cache_key) {
            return Ok(token);
        }
        let flight = {
            let mut inflight = self
                .token_inflight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inflight.len() >= 256 {
                inflight.retain(|_, lock| lock.strong_count() > 0);
            }
            match inflight.get(&cache_key).and_then(Weak::upgrade) {
                Some(flight) => flight,
                None => {
                    let flight = Arc::new(TokenFlight::default());
                    inflight.insert(cache_key, Arc::downgrade(&flight));
                    flight
                }
            }
        };
        let joined = flight.attempts.load(std::sync::atomic::Ordering::Acquire);
        let mut failure = flight.failure.lock().await;
        if let Some(token) = self.cached_token(&cache_key) {
            return Ok(token);
        }
        if flight.attempts.load(std::sync::atomic::Ordering::Acquire) != joined
            && let Some(failure) = failure.as_ref()
        {
            return Err(failure.error());
        }
        let result = self
            .mint_installation_token(app, installation, repo, permissions, cache_key)
            .await;
        *failure = result.as_ref().err().map(MintFailure::capture);
        flight
            .attempts
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        result
    }

    async fn mint_installation_token(
        &self,
        app: &App,
        installation: u64,
        repo: Option<u64>,
        permissions: Permissions,
        cache_key: TokenCacheKey,
    ) -> Result<String> {
        let permissions_body = match permissions {
            Permissions::Comments => {
                // Replies and reactions on PR conversations need Pull requests
                // write; Issues write alone is refused there.
                json!({"pull_requests": "write", "metadata": "read"})
            }
            Permissions::Review => {
                json!({
                    "contents": "read", "pull_requests": "write",
                    "checks": "write", "metadata": "read"
                })
            }
            Permissions::Index => json!({"contents": "read", "metadata": "read"}),
            Permissions::Checks => json!({"checks": "write", "metadata": "read"}),
            Permissions::ReadPulls => {
                json!({"contents": "read", "pull_requests": "read", "metadata": "read"})
            }
            Permissions::Fix => {
                json!({"contents":"write","pull_requests":"write","metadata":"read"})
            }
            Permissions::FixWorkflows => {
                json!({"contents":"write","pull_requests":"write","metadata":"read","workflows":"write"})
            }
        };
        let mut body = json!({"permissions": permissions_body});
        if let Some(id) = repo {
            body["repository_ids"] = json!([id]);
        }
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/app/installations/{installation}/access_tokens"),
                &self.jwt_for(app)?,
                Some(body),
            )
            .await?;
        let token = response["token"]
            .as_str()
            .context("GitHub token response missing token")?
            .to_string();
        let explicit_valid_for = response["expires_at"]
            .as_str()
            .and_then(crate::timeutil::parse_rfc3339)
            .map(|at| {
                std::time::Duration::try_from(at - crate::timeutil::now_utc()).unwrap_or_default()
            });
        let valid_for = explicit_valid_for.unwrap_or(INSTALLATION_TOKEN_LIFETIME);
        crate::redact::register_expiring(&token, valid_for);
        // Only cache tokens with an explicit server expiry (GitHub always returns
        // expires_at 1h ahead); unexpiring test fixtures bypass the cache.
        if let Some(ttl) = explicit_valid_for
            .and_then(|d| d.checked_sub(TOKEN_CACHE_MARGIN))
            .filter(|d| !d.is_zero())
        {
            let expires_at = Instant::now() + ttl.min(TOKEN_CACHE_MAX_TTL);
            let mut cache = self
                .token_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.len() >= 256 {
                let now = Instant::now();
                cache.retain(|_, (_, exp)| now < *exp);
            }
            if cache.len() < 512 {
                cache.insert(cache_key, (token.clone(), expires_at));
            }
        }
        Ok(token)
    }
}
