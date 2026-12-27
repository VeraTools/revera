use super::{
    ChatMessage, Completion, FallbackReason, LedgerEntry, LedgerHandle, ModelClient, ProviderError,
    ToolSpec, Usage,
};
use crate::config::{ModelRoute, Protocol, ReasoningEffort};
use crate::timeutil::{OffsetDateTime, now_utc, parse_rfc2822};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Maximum response size buffered for 2xx provider completions / model lists.
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum response size buffered for non-2xx provider error bodies.
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Process-wide pooled HTTP client (per active Tokio runtime) with bundled
/// Mozilla roots and redirects disabled (preventing cross-origin forwarding
/// of `x-api-key`, `x-goog-api-key`, and `extra_headers`).
///
/// Keying by `tokio::runtime::Id` shares one connection pool across the entire
/// process in production while keeping independent `#[tokio::test]` runtimes
/// from borrowing connections whose driver runtime has already shut down.
pub fn shared_http_client() -> Result<reqwest::Client, ProviderError> {
    let build = || {
        crate::tls::with_bundled_roots(reqwest::Client::builder())
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("revera/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ProviderError::Other(e.to_string()))
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return build();
    };
    static CLIENTS: OnceLock<
        Mutex<std::collections::VecDeque<(tokio::runtime::Id, reqwest::Client)>>,
    > = OnceLock::new();
    const MAX_CACHED_RUNTIMES: usize = 8;
    let cache = CLIENTS.get_or_init(|| Mutex::new(std::collections::VecDeque::new()));
    let id = handle.id();
    {
        let mut guard = cache.lock().unwrap();
        if let Some(pos) = guard.iter().position(|(k, _)| *k == id) {
            let entry = guard.remove(pos).unwrap();
            let client = entry.1.clone();
            guard.push_back(entry);
            return Ok(client);
        }
    }
    let client = build()?;
    let mut guard = cache.lock().unwrap();
    if let Some(pos) = guard.iter().position(|(k, _)| *k == id) {
        let entry = guard.remove(pos).unwrap();
        let existing = entry.1.clone();
        guard.push_back(entry);
        return Ok(existing);
    }
    if guard.len() >= MAX_CACHED_RUNTIMES {
        guard.pop_front();
    }
    guard.push_back((id, client.clone()));
    Ok(client)
}

/// Stable id for this process run, used by routes that set `session_header`
/// (e.g. OpenCode Go's `x-opencode-session`).
fn run_session_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// Read the API key configured by `route.api_key_env`, trimmed and registered.
pub fn from_route_api_key(route: &ModelRoute) -> Result<String, ProviderError> {
    let env_name = route.api_key_env.clone().unwrap_or_default();
    crate::redact::secret_env(&env_name).ok_or(ProviderError::MissingKey(env_name))
}

/// Headers shared by all four HTTP adapters: the route's extra_headers plus
/// its `session_header` carrying the per-run id. Values of credential-bearing
/// `extra_headers` are registered for redaction without redacting public
/// routing headers (e.g. `x-model` or `anthropic-beta`) out of JSON bodies.
pub fn route_headers(route: &ModelRoute) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = route
        .extra_headers
        .iter()
        .map(|(k, v)| {
            if crate::config::is_sensitive_header_name(k) {
                crate::redact::register(v);
            }
            (k.clone(), v.clone())
        })
        .collect();
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    if let Some(name) = &route.session_header {
        headers.push((name.clone(), run_session_id().to_string()));
    }
    headers
}

/// Stable, opaque cache key for route-scoped learned compatibility, hashing
/// the full configured base URL (including query values), model, and sorted
/// extra headers so distinct gateway targets never alias and raw secrets
/// never appear in cache keys.
pub fn route_compat_key(protocol: &str, base: &str, route: &ModelRoute) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(protocol.as_bytes());
    h.update([0]);
    h.update(normalize_base_url(base, None).as_bytes());
    h.update([0]);
    let model = if protocol == "gemini" {
        route.model.strip_prefix("models/").unwrap_or(&route.model)
    } else {
        &route.model
    };
    h.update(model.as_bytes());
    let mut headers: Vec<(&String, &String)> = route.extra_headers.iter().collect();
    headers.sort_by(|a, b| a.0.cmp(b.0));
    for (k, v) in headers {
        h.update([0]);
        h.update(k.as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
    }
    hex::encode(h.finalize())
}

/// Strip a trailing path slash and optional duplicate version suffix (e.g.
/// `/v1` or `/v1beta`) from `base` without mutating any query string.
pub fn normalize_base_url(base: &str, strip_suffix: Option<&str>) -> String {
    if let Ok(mut parsed) = url::Url::parse(base) {
        let mut path = parsed.path().trim_end_matches('/').to_string();
        if let Some(suffix) = strip_suffix
            && let Some(stripped) = path.strip_suffix(suffix)
        {
            path = stripped.to_string();
        }
        parsed.set_path(&path);
        let out = parsed.to_string();
        if parsed.query().is_none() && parsed.fragment().is_none() {
            return out.trim_end_matches('/').to_string();
        }
        return out;
    }
    let trimmed = base.trim_end_matches('/');
    match strip_suffix {
        Some(suffix) => trimmed.strip_suffix(suffix).unwrap_or(trimmed).to_string(),
        None => trimmed.to_string(),
    }
}

/// Append `endpoint_path` to `base` while preserving any query string
/// (e.g. Azure OpenAI `?api-version=...` or gateway query parameters) and
/// optionally stripping a duplicate trailing path suffix (such as `/v1` or
/// `/v1beta`) before joining.
pub fn join_endpoint_url(base: &str, strip_suffix: Option<&str>, endpoint_path: &str) -> String {
    if let Ok(mut parsed) = url::Url::parse(base) {
        let mut path = parsed.path().trim_end_matches('/').to_string();
        if let Some(suffix) = strip_suffix
            && let Some(stripped) = path.strip_suffix(suffix)
        {
            path = stripped.to_string();
        }
        let ep = endpoint_path.trim_start_matches('/');
        if path.is_empty() {
            parsed.set_path(&format!("/{ep}"));
        } else {
            parsed.set_path(&format!("{path}/{ep}"));
        }
        return parsed.to_string();
    }
    let trimmed = base.trim_end_matches('/');
    let trimmed = match strip_suffix {
        Some(suffix) => trimmed.strip_suffix(suffix).unwrap_or(trimmed),
        None => trimmed,
    };
    format!("{trimmed}{endpoint_path}")
}

/// Reconcile a thinking-token budget with `max_out`, keeping at least 1024
/// tokens of headroom for the answer and at least `min_budget` tokens for
/// thinking (raising `max_out` to `budget + max(max_out, 1024)` when needed).
pub fn reconcile_thinking_budget(requested: u64, max_out: u64, min_budget: u64) -> (u64, u64) {
    let budget = requested.min(max_out.saturating_sub(1024)).max(min_budget);
    let effective_max = if budget == 0 {
        max_out
    } else if max_out <= budget.saturating_add(1024) {
        budget.saturating_add(max_out.max(1024))
    } else {
        max_out
    };
    (budget, effective_max)
}

/// Ensure a tool-call argument payload is a JSON object for protocols
/// (Anthropic, Gemini) that reject non-object tool inputs during replay.
pub fn ensure_json_object(value: &Value) -> Value {
    match value {
        Value::Object(_) => value.clone(),
        Value::Null => serde_json::json!({}),
        other => serde_json::json!({"_value": other}),
    }
}

/// Shared HTTP error & JSON parsing helper for protocol adapters.
pub fn parse_json_response(status: u16, body: &str) -> Result<Value, ProviderError> {
    if !(200..300).contains(&status) {
        return Err(ProviderError::Http(format!(
            "HTTP {status}: {}",
            crate::text::excerpt_bytes(body, 400)
        )));
    }
    serde_json::from_str(body).map_err(|e| {
        ProviderError::Other(format!(
            "bad JSON response: {e}: {}",
            crate::text::excerpt_bytes(body, 300)
        ))
    })
}

/// Route-scoped compatibility adjustments confirmed by a usable 2xx response.
/// Reasoning drops and caps are per-request and intentionally excluded here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LearnedCompat {
    pub tokens_key: Option<String>,
    pub drop_temperature: bool,
    pub drop_cache_hint: bool,
    pub drop_provider_state: bool,
    pub drop_developer_role: bool,
    /// Learned Anthropic thinking mode (`Some(true)` = Budget, `Some(false)` = Adaptive).
    pub anthropic_budget_mode: Option<bool>,
}

impl LearnedCompat {
    pub fn merge(&mut self, other: &Self) {
        if other.tokens_key.as_deref() == Some("max_completion_tokens") {
            self.tokens_key = other.tokens_key.clone();
        }
        self.drop_temperature |= other.drop_temperature;
        self.drop_cache_hint |= other.drop_cache_hint;
        self.drop_provider_state |= other.drop_provider_state;
        self.drop_developer_role |= other.drop_developer_role;
        if self.anthropic_budget_mode.is_none() {
            self.anthropic_budget_mode = other.anthropic_budget_mode;
        }
    }

    pub fn merge_from_attempt(&mut self, attempt: &AttemptState) {
        if attempt.tokens_key == "max_completion_tokens" {
            self.tokens_key = Some(attempt.tokens_key.clone());
        }
        self.drop_temperature |= attempt.drop_temperature;
        self.drop_cache_hint |= attempt.drop_cache_hint;
        self.drop_provider_state |= attempt.drop_provider_state;
        self.drop_developer_role |= attempt.drop_developer_role;
        if attempt.drop_reasoning {
            self.anthropic_budget_mode = None;
        } else if self.anthropic_budget_mode.is_none() {
            self.anthropic_budget_mode = attempt.anthropic_budget_mode;
        }
    }

    pub fn apply_to(&self, attempt: &mut AttemptState) {
        if let Some(key) = &self.tokens_key {
            attempt.tokens_key.clone_from(key);
        }
        attempt.drop_temperature |= self.drop_temperature;
        attempt.drop_cache_hint |= self.drop_cache_hint;
        attempt.drop_provider_state |= self.drop_provider_state;
        attempt.drop_developer_role |= self.drop_developer_role;
        if attempt.anthropic_budget_mode.is_none() {
            attempt.anthropic_budget_mode = self.anthropic_budget_mode;
        }
    }

    fn is_empty(&self) -> bool {
        self.tokens_key.is_none()
            && !self.drop_temperature
            && !self.drop_cache_hint
            && !self.drop_provider_state
            && !self.drop_developer_role
            && self.anthropic_budget_mode.is_none()
    }
}

/// Per-request mutable state carried across attempts (retry / same-slot
/// fallbacks). E.g. openai-chat flips `tokens_key` from `max_tokens` to
/// `max_completion_tokens`; openai-responses sets `drop_temperature`.
#[derive(Debug, Clone)]
pub struct AttemptState {
    pub tokens_key: String,
    pub drop_temperature: bool,
    pub drop_reasoning: bool,
    /// Omit provider prompt-cache hints after a provider rejects them.
    pub drop_cache_hint: bool,
    /// Omit echoed opaque `provider_state` items (e.g. encrypted reasoning)
    /// when a load-balanced endpoint cannot decrypt items from another key.
    pub drop_provider_state: bool,
    /// Send the system prompt as `instructions` after a provider rejects the
    /// `developer` role.
    pub drop_developer_role: bool,
    /// Per-attempt marker: whether `build()` sent a `developer` message.
    pub sent_developer_role: bool,
    /// Per-request fallback: omit echoed prior reasoning items for this
    /// failing transcript only (e.g. dangling item without following output),
    /// without disabling encrypted reasoning on future fresh transcripts.
    pub drop_reasoning_items: bool,
    /// Per-attempt marker: true only when `build()` actually emitted prior
    /// opaque `provider_state` items in the outbound payload.
    pub sent_provider_state: bool,
    /// Per-attempt marker: whether `build()` actually sent `temperature`.
    /// `None` when `parse()` is invoked directly without `build()` in unit tests.
    pub sent_temperature: Option<bool>,
    /// Per-attempt marker: whether `build()` actually sent reasoning fields.
    /// `None` when `parse()` is invoked directly without `build()` in unit tests.
    pub sent_reasoning: Option<bool>,
    /// Actual wire mode, independent of changes learned by concurrent calls.
    pub sent_anthropic_budget: Option<bool>,
    /// After a 400 that rejected the requested effort, cap subsequent
    /// attempts to this level before falling back to dropping reasoning.
    pub reasoning_cap: Option<ReasoningEffort>,
    /// An Anthropic thinking-mode rejection was already retried in the other mode.
    pub thinking_mode_retried: bool,
    /// Shared Anthropic thinking mode (`Some(true)` = Budget, `Some(false)` = Adaptive).
    pub anthropic_budget_mode: Option<bool>,
}

impl Default for AttemptState {
    fn default() -> Self {
        Self {
            tokens_key: "max_tokens".into(),
            drop_temperature: false,
            drop_reasoning: false,
            drop_cache_hint: false,
            drop_provider_state: false,
            drop_developer_role: false,
            sent_developer_role: false,
            drop_reasoning_items: false,
            sent_provider_state: false,
            sent_temperature: None,
            sent_reasoning: None,
            sent_anthropic_budget: None,
            reasoning_cap: None,
            thinking_mode_retried: false,
            anthropic_budget_mode: None,
        }
    }
}

#[cfg(test)]
impl AttemptState {
    /// Merge rejected-field and encrypted-state compatibility adjustments: token
    /// key, temperature, cache hints, and dropping un-decryptable provider state.
    /// Reasoning fallbacks and retry guards stay per-request and are never copied.
    fn merge_adjustments(&mut self, other: &Self) {
        let mut compat = LearnedCompat::default();
        compat.merge_from_attempt(other);
        compat.apply_to(self);
    }
}

/// Requested effort after applying `attempt.reasoning_cap`.
pub fn capped_effort(requested: ReasoningEffort, attempt: &AttemptState) -> ReasoningEffort {
    match attempt.reasoning_cap {
        Some(cap) if requested > cap => cap,
        _ => requested,
    }
}

/// Thinking-token budget after applying `attempt.reasoning_cap`. An explicit
/// `budget_tokens` wins over the effort mapping, but a cap still lowers it,
/// so a capped call (the agent's wrap-up turn) is cheaper on budget routes too.
pub fn capped_budget(
    explicit: Option<u64>,
    requested: ReasoningEffort,
    attempt: &AttemptState,
) -> u64 {
    match (explicit, attempt.reasoning_cap) {
        (Some(b), Some(cap)) => b.min(cap.budget()),
        (Some(b), None) => b,
        (None, _) => capped_effort(requested, attempt).budget(),
    }
}

/// What the adapter asks the transport to do with a response.
pub enum Parse {
    /// Successfully parsed assistant message + token usage.
    Ok(ChatMessage, Usage),
    /// Retry this same request shape after mutating AttemptState
    /// (e.g. max_tokens -> max_completion_tokens). Consumes a new
    /// ledger slot like any attempt.
    RetrySameSlot(String),
    /// Fatal parse/HTTP error without usage metadata.
    Err(ProviderError),
    /// Fatal parse error where the provider still reported billable token usage
    /// (e.g. output truncated at `max_output_tokens` with empty text).
    ErrWithUsage(ProviderError, Usage),
    /// A model reply Revera cannot use: truncated, or with a malformed call.
    UnusableReply(ProviderError, Usage),
}

/// Shared 400 fallback detection for temperature and reasoning/thinking fields.
/// Checks `temperature` *before* `reason_keys` because reasoning models often
/// mention both words in `"temperature is not supported with reasoning"`.
/// Each fallback is gated on whether that field was actually emitted on the
/// failing attempt.
pub fn detect_400_fallback(
    status: u16,
    body: &str,
    attempt: &mut AttemptState,
    reason_keys: &[&str],
    requested_effort: ReasoningEffort,
) -> Option<Parse> {
    if status != 400 {
        return None;
    }
    if attempt.sent_temperature.unwrap_or(true)
        && !attempt.drop_temperature
        && body.contains("temperature")
    {
        attempt.drop_temperature = true;
        return Some(Parse::RetrySameSlot(
            "400: retrying without temperature".into(),
        ));
    }
    if attempt.sent_reasoning.unwrap_or(true)
        && !attempt.drop_reasoning
        && reason_keys.iter().any(|k| body.contains(k))
    {
        // effort step-down: a provider that rejects xhigh/max often still
        // accepts high; only fall through to dropping reasoning when we're
        // already capped or never asked above high.
        if attempt.reasoning_cap.is_none() && requested_effort > ReasoningEffort::High {
            attempt.reasoning_cap = Some(ReasoningEffort::High);
            return Some(Parse::RetrySameSlot(
                "400: retrying with reasoning effort high".into(),
            ));
        }
        attempt.drop_reasoning = true;
        return Some(Parse::RetrySameSlot(
            "400: retrying without reasoning".into(),
        ));
    }
    None
}

/// A fully materialized HTTP request.
pub struct HttpRequestSpec {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

/// Synchronous wire-format adapter: builds request specs and interprets
/// responses. No I/O — HttpTransport owns the socket and retry loop.
pub trait ProtocolAdapter: Send + Sync {
    fn label(&self) -> String;
    /// Opaque route identity used to scope shared `LearnedCompat` entries.
    fn compat_key(&self) -> String {
        self.label()
    }
    fn model(&self) -> &str;
    /// Reasoning effort the route was configured with ("none" when off).
    fn requested_reasoning(&self) -> String;
    /// The effort `build()` would emit for this attempt state ("none" when
    /// reasoning is disabled or dropped).
    fn effective_reasoning(&self, attempt: &AttemptState) -> String;
    fn build(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        attempt: &mut AttemptState,
    ) -> Result<HttpRequestSpec, ProviderError>;
    fn parse(&self, status: u16, body: &str, attempt: &mut AttemptState) -> Parse;
}

/// Construct a protocol-specific `ModelClient` for any HTTP `Protocol`.
/// When `api_key` is `Some`, it is trimmed and registered directly (e.g.
/// dashboard probes); otherwise the key is resolved from `route.api_key_env`.
pub fn build_client(
    route: ModelRoute,
    api_key: Option<String>,
    cache_key: Option<String>,
    transport: HttpTransport,
) -> Result<Arc<dyn ModelClient>, ProviderError> {
    let key = match api_key {
        Some(k) => k,
        None => from_route_api_key(&route)?,
    };
    match route.protocol {
        Protocol::OpenaiChat => Ok(Arc::new(HttpClient {
            adapter: super::openai_chat::OpenAiChatAdapter::with_api_key(route, key)
                .with_cache_key(cache_key),
            transport,
        })),
        Protocol::OpenaiResponses => Ok(Arc::new(HttpClient {
            adapter: super::openai_responses::OpenAiResponsesAdapter::with_api_key(route, key)
                .with_cache_key(cache_key),
            transport,
        })),
        Protocol::Anthropic => Ok(Arc::new(HttpClient {
            adapter: super::anthropic::AnthropicAdapter::with_api_key(route, key),
            transport,
        })),
        Protocol::Gemini => {
            let counter = transport.ledger.gemini_call_counter();
            Ok(Arc::new(HttpClient {
                adapter: super::gemini::GeminiAdapter::with_api_key(route, key)
                    .with_id_counter(counter),
                transport,
            }))
        }
        Protocol::Scripted => Err(ProviderError::Other(
            "build_client requires an HTTP protocol".into(),
        )),
    }
}

pub enum BodyReadError {
    Reqwest(reqwest::Error),
    TooLarge(usize),
}

/// Stream a response body up to `max_bytes`. When `truncate` is true (used for
/// non-2xx error bodies), reading stops as soon as `max_bytes` are buffered;
/// when false (2xx JSON payloads), exceeding `max_bytes` fails cleanly.
pub async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
    truncate: bool,
) -> Result<Vec<u8>, BodyReadError> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(BodyReadError::Reqwest)? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            if truncate {
                let take = max_bytes.saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..take]);
                break;
            }
            return Err(BodyReadError::TooLarge(max_bytes));
        }
        buf.extend_from_slice(&chunk);
        if truncate && buf.len() >= max_bytes {
            break;
        }
    }
    Ok(buf)
}

/// Stream a response body as lossy UTF-8 up to `max_bytes`.
pub async fn read_bounded_body(
    resp: reqwest::Response,
    max_bytes: usize,
    truncate: bool,
) -> Result<String, BodyReadError> {
    let buf = read_bounded_bytes(resp, max_bytes, truncate).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

const MAX_RETRY_AFTER_SECS: f64 = 60.0;

/// Per-request ledger identity, captured once per `send()` call.
struct Telemetry {
    label: String,
    model: String,
    requested: String,
}

/// Ensures every reserved ledger slot is accounted for even if a task is
/// cancelled mid-request (via timeout or abort), preventing `reserved` leaks.
struct ReservationGuard<'a> {
    ledger: &'a LedgerHandle,
    role: &'a str,
    tel: &'a Telemetry,
    effective: String,
    start: Instant,
    retries_used: u32,
    sent: bool,
    armed: bool,
    unusable_reply: bool,
}

impl<'a> ReservationGuard<'a> {
    fn new(
        ledger: &'a LedgerHandle,
        role: &'a str,
        tel: &'a Telemetry,
        start: Instant,
        retries_used: u32,
    ) -> Self {
        Self {
            ledger,
            role,
            tel,
            effective: tel.requested.clone(),
            start,
            retries_used,
            sent: false,
            armed: true,
            unusable_reply: false,
        }
    }

    fn record(mut self, e: LedgerEntry) {
        self.armed = false;
        self.ledger.record(LedgerEntry {
            role: self.role.to_string(),
            route: self.tel.label.clone(),
            model: self.tel.model.clone(),
            requested_reasoning: self.tel.requested.clone(),
            effective_reasoning: self.effective.clone(),
            unusable_reply: self.unusable_reply,
            ..e
        });
    }

    fn record_err(self, error: String, retries: u32, usage: Option<Usage>) {
        let u = usage.unwrap_or_default();
        let latency_ms = self.start.elapsed().as_millis() as u64;
        self.record(LedgerEntry {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            cached_prompt_tokens: u.cached_prompt_tokens,
            cache_write_tokens: u.cache_write_tokens,
            reasoning_tokens: u.reasoning_tokens,
            latency_ms,
            retries,
            error: Some(error),
            ..Default::default()
        });
    }
}

impl Drop for ReservationGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        if self.sent {
            self.ledger.record(LedgerEntry {
                role: self.role.to_string(),
                route: self.tel.label.clone(),
                model: self.tel.model.clone(),
                requested_reasoning: self.tel.requested.clone(),
                effective_reasoning: self.effective.clone(),
                latency_ms: self.start.elapsed().as_millis() as u64,
                retries: self.retries_used,
                error: Some("request cancelled".into()),
                ..Default::default()
            });
        } else {
            self.ledger.release();
        }
    }
}

/// Shared attempt loop: ledger reservation per attempt, 408/429/5xx + transient
/// retry with Retry-After + exponential backoff + jitter, ledger entries for
/// every attempt (success and failure), latency accounting.
pub struct HttpTransport {
    pub http: reqwest::Client,
    pub timeout: Duration,
    pub ledger: LedgerHandle,
    pub max_requests: u32,
    pub retries: u32,
    /// Pipeline role recorded on every ledger entry.
    pub role: String,
    /// Client-local mirror of learned adjustments (also shared via `ledger`).
    learned: Mutex<LearnedCompat>,
}

impl HttpTransport {
    pub fn new(
        ledger: LedgerHandle,
        max_requests: u32,
        retries: u32,
        role: &str,
        timeout_secs: u64,
    ) -> Result<Self, ProviderError> {
        let http = shared_http_client()?;
        Ok(Self {
            http,
            timeout: Duration::from_secs(timeout_secs),
            ledger,
            max_requests,
            retries,
            role: role.to_string(),
            learned: Mutex::new(LearnedCompat::default()),
        })
    }

    fn backoff(attempt: u32) -> Duration {
        let base = (0.5 * 2f64.powi(attempt.saturating_sub(1) as i32)).min(MAX_RETRY_AFTER_SECS);
        // Equal jitter in [0.5 * base, base] to spread concurrent retry bursts.
        let bits = (uuid::Uuid::new_v4().as_u128() & 0xffff) as f64 / 65535.0;
        Duration::from_secs_f64(base * (0.5 + 0.5 * bits))
    }

    pub fn retry_delay(header: Option<&str>, attempt: u32, now: OffsetDateTime) -> Duration {
        if let Some(value) = header.map(str::trim) {
            if let Ok(seconds) = value.parse::<f64>() {
                if seconds.is_finite() && seconds >= 0.0 {
                    return Duration::from_secs_f64(seconds.min(MAX_RETRY_AFTER_SECS));
                }
            } else if let Some(date) = parse_rfc2822(value) {
                let seconds = std::time::Duration::try_from(date - now).unwrap_or_default();
                return seconds.min(Duration::from_secs_f64(MAX_RETRY_AFTER_SECS));
            }
        }
        Self::backoff(attempt)
    }

    pub async fn send<A: ProtocolAdapter>(
        &self,
        adapter: &A,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<Completion, ProviderError> {
        self.send_capped(adapter, messages, tools, None).await
    }

    /// `send` with the reasoning effort capped from the first attempt.
    pub async fn send_capped<A: ProtocolAdapter>(
        &self,
        adapter: &A,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        cap: Option<ReasoningEffort>,
    ) -> Result<Completion, ProviderError> {
        let tel = Telemetry {
            label: adapter.label(),
            model: adapter.model().to_string(),
            requested: adapter.requested_reasoning(),
        };
        let compat_key = adapter.compat_key();
        let mut attempt = AttemptState {
            reasoning_cap: cap,
            ..AttemptState::default()
        };
        let mut pending = LearnedCompat::default();
        let mut retries_used = 0u32;
        loop {
            let attempt_start = Instant::now();
            // reserve a slot for every HTTP attempt, including retries and
            // same-slot fallbacks
            if !self.ledger.try_reserve(self.max_requests) {
                return Err(ProviderError::BudgetExhausted);
            }
            let mut guard =
                ReservationGuard::new(&self.ledger, &self.role, &tel, attempt_start, retries_used);

            // Pick up adjustments learned on this client or sibling clients sharing the ledger.
            self.learned.lock().unwrap().apply_to(&mut attempt);
            self.ledger
                .learned_compat(&compat_key, &tel.model)
                .apply_to(&mut attempt);

            let spec = match adapter.build(messages, tools, &mut attempt) {
                Ok(s) => s,
                Err(e) => {
                    guard.effective = adapter.effective_reasoning(&attempt);
                    let e = diagnostic_error(e);
                    guard.record_err(e.to_string(), retries_used, None);
                    return Err(e);
                }
            };
            // effort actually sent on this attempt; captured right after
            // build() so later parse-time mutations don't rewrite history
            guard.effective = adapter.effective_reasoning(&attempt);

            let mut headers = HeaderMap::new();
            for (k, v) in &spec.headers {
                let name = match HeaderName::from_bytes(k.as_bytes()) {
                    Ok(n) => n,
                    Err(e) => {
                        let err = diagnostic_error(ProviderError::Other(format!(
                            "invalid header name {k:?}: {e}"
                        )));
                        guard.record_err(err.to_string(), retries_used, None);
                        return Err(err);
                    }
                };
                let value = match HeaderValue::from_str(v) {
                    Ok(val) => val,
                    Err(e) => {
                        let err = diagnostic_error(ProviderError::Other(format!(
                            "invalid header value for {k}: {e}"
                        )));
                        guard.record_err(err.to_string(), retries_used, None);
                        return Err(err);
                    }
                };
                headers.insert(name, value);
            }

            let mut body = spec.body;
            crate::redact::json(&mut body);
            let req = self
                .http
                .post(&spec.url)
                .timeout(self.timeout)
                .headers(headers)
                .json(&body);

            guard.sent = true;
            // A proxy that sends headers early (keepalive) leaves the wait in
            // the body read: a 2xx or 400 body that never arrives is a
            // transport error (400 relies on the body to classify upstream or
            // field errors); other error statuses keep their status handling.
            enum FetchOutcome {
                Response {
                    status: u16,
                    retry_after: Option<String>,
                    text: String,
                },
                TooLarge {
                    status: u16,
                    limit: usize,
                },
                Transport {
                    failed_status: Option<u16>,
                    error: reqwest::Error,
                },
            }

            let result = match req.send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let retry_after = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|h| h.to_str().ok())
                        .map(str::to_string);
                    let is_ok = (200..300).contains(&status);
                    let (limit, truncate) = if is_ok {
                        (MAX_RESPONSE_BYTES, false)
                    } else {
                        (MAX_ERROR_BODY_BYTES, true)
                    };
                    match read_bounded_body(resp, limit, truncate).await {
                        Ok(text) => FetchOutcome::Response {
                            status,
                            retry_after,
                            text,
                        },
                        Err(BodyReadError::TooLarge(limit)) => {
                            FetchOutcome::TooLarge { status, limit }
                        }
                        Err(BodyReadError::Reqwest(e)) if is_ok || status == 400 => {
                            FetchOutcome::Transport {
                                failed_status: Some(status),
                                error: e,
                            }
                        }
                        Err(BodyReadError::Reqwest(_)) => FetchOutcome::Response {
                            status,
                            retry_after,
                            text: String::new(),
                        },
                    }
                }
                Err(e) => FetchOutcome::Transport {
                    failed_status: None,
                    error: e,
                },
            };

            match result {
                FetchOutcome::TooLarge { status, limit } => {
                    let err = diagnostic_error(ProviderError::Failure {
                        reason: FallbackReason::MalformedResponse,
                        message: format!("HTTP {status} response exceeded {} byte limit", limit),
                    });
                    guard.record_err(err.to_string(), retries_used, None);
                    return Err(err);
                }
                FetchOutcome::Response {
                    status,
                    retry_after,
                    text,
                } => {
                    if status == 408 || status == 429 || status >= 500 {
                        if retries_used < self.retries {
                            guard.record_err(format!("HTTP {status} (will retry)"), 0, None);
                            retries_used += 1;
                            let d =
                                Self::retry_delay(retry_after.as_deref(), retries_used, now_utc());
                            tokio::time::sleep(d).await;
                            continue;
                        }
                        let err = if status == 408 {
                            diagnostic_error(ProviderError::Failure {
                                reason: FallbackReason::Timeout,
                                message: format!(
                                    "HTTP 408: {}",
                                    crate::text::excerpt_bytes(&text, 400)
                                ),
                            })
                        } else {
                            diagnostic_error(ProviderError::RetryExhausted(format!(
                                "HTTP {status}: {}",
                                crate::text::excerpt_bytes(&text, 400)
                            )))
                        };
                        guard.record_err(err.to_string(), retries_used, None);
                        return Err(err);
                    }
                    if status == 400
                        && let Some(reason) = wrapped_upstream_failure(&text)
                    {
                        if reason == FallbackReason::RateLimitOrServer
                            && retries_used < self.retries
                        {
                            guard.record_err(
                                "HTTP 400 wrapped rate-limit/server error (will retry)".into(),
                                0,
                                None,
                            );
                            retries_used += 1;
                            let d =
                                Self::retry_delay(retry_after.as_deref(), retries_used, now_utc());
                            tokio::time::sleep(d).await;
                            continue;
                        }
                        let err = diagnostic_error(ProviderError::Failure {
                            reason,
                            message: format!(
                                "HTTP 400: {}",
                                crate::text::excerpt_bytes(&text, 400)
                            ),
                        });
                        guard.record_err(err.to_string(), retries_used, None);
                        return Err(err);
                    }
                    let parsed = match adapter.parse(status, &text, &mut attempt) {
                        Parse::Ok(message, usage)
                            if message.tool_calls.is_empty()
                                && message
                                    .content
                                    .as_deref()
                                    .is_none_or(|s| s.trim().is_empty()) =>
                        {
                            Parse::ErrWithUsage(
                                ProviderError::Other("empty provider response".into()),
                                usage,
                            )
                        }
                        parsed => parsed,
                    };
                    guard.unusable_reply = matches!(parsed, Parse::UnusableReply(..));
                    match parsed {
                        Parse::Ok(message, usage) => {
                            if attempt.drop_reasoning {
                                pending.anthropic_budget_mode = None;
                            }
                            if !pending.is_empty() {
                                self.learned.lock().unwrap().merge(&pending);
                                self.ledger
                                    .merge_learned_compat(&compat_key, &tel.model, &pending);
                            }
                            let latency = attempt_start.elapsed().as_millis() as u64;
                            guard.record(LedgerEntry {
                                prompt_tokens: usage.prompt_tokens,
                                completion_tokens: usage.completion_tokens,
                                cached_prompt_tokens: usage.cached_prompt_tokens,
                                cache_write_tokens: usage.cache_write_tokens,
                                reasoning_tokens: usage.reasoning_tokens,
                                latency_ms: latency,
                                retries: retries_used,
                                error: None,
                                ..Default::default()
                            });
                            tracing::debug!(
                                route = tel.label,
                                model = tel.model,
                                prompt_tokens = usage.prompt_tokens,
                                latency_ms = latency,
                                "model request"
                            );
                            return Ok(Completion {
                                message,
                                usage,
                                model: tel.model.clone(),
                                latency_ms: latency,
                            });
                        }
                        Parse::RetrySameSlot(reason) => {
                            if status == 400 {
                                pending.merge_from_attempt(&attempt);
                            }
                            guard.record_err(reason, 0, None);
                            continue;
                        }
                        Parse::Err(e) => {
                            let reason = classify_http_failure(status, &text);
                            let e = if let Some(reason) = reason {
                                ProviderError::Failure {
                                    reason,
                                    message: e.to_string(),
                                }
                            } else {
                                e
                            };
                            let e = diagnostic_error(e);
                            guard.record_err(e.to_string(), retries_used, None);
                            return Err(e);
                        }
                        Parse::ErrWithUsage(e, usage) | Parse::UnusableReply(e, usage) => {
                            let reason = classify_http_failure(status, &text);
                            let e = if let Some(reason) = reason {
                                ProviderError::Failure {
                                    reason,
                                    message: e.to_string(),
                                }
                            } else {
                                e
                            };
                            let e = diagnostic_error(e);
                            guard.record_err(e.to_string(), retries_used, Some(usage));
                            return Err(e);
                        }
                    }
                }
                FetchOutcome::Transport {
                    failed_status,
                    error: e,
                } => {
                    let reason = if e.is_timeout() {
                        FallbackReason::Timeout
                    } else {
                        FallbackReason::Transport
                    };
                    let transient =
                        e.is_timeout() || e.is_connect() || e.is_body() || e.is_decode();
                    let raw = e.without_url().to_string();
                    let message = match failed_status {
                        Some(status) => crate::redact::diagnostic(&format!(
                            "HTTP {status} body read failed: {raw}"
                        )),
                        None => crate::redact::diagnostic(&raw),
                    };
                    if transient && retries_used < self.retries {
                        guard.record_err(format!("{message} (will retry)"), 0, None);
                        retries_used += 1;
                        tokio::time::sleep(Self::retry_delay(None, retries_used, now_utc())).await;
                        continue;
                    }
                    let err = diagnostic_error(ProviderError::Failure { reason, message });
                    guard.record_err(err.to_string(), retries_used, None);
                    return Err(err);
                }
            }
        }
    }
}

fn error_code(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v["error"]["code"]
        .as_str()
        .or_else(|| v["error"]["type"].as_str())
        .or_else(|| v["error"]["status"].as_str())
        .or_else(|| v["code"].as_str())
        .map(str::to_ascii_lowercase)
}

fn is_quota_or_policy(lower_body: &str, code: Option<&str>) -> bool {
    matches!(
        code,
        Some("insufficient_quota" | "insufficient_user_quota" | "content_policy_rejected")
    ) || lower_body.contains("insufficient_quota")
        || lower_body.contains("insufficient_user_quota")
        || lower_body.contains("content_policy_rejected")
        || lower_body.contains("usage policy")
}

fn error_numeric_code(body: &str) -> Option<u64> {
    let v: Value = serde_json::from_str(body).ok()?;
    v["error"]["code"].as_u64().or_else(|| v["code"].as_u64())
}

fn wrapped_upstream_failure(body: &str) -> Option<FallbackReason> {
    let lower = body.to_ascii_lowercase();
    let code = error_code(body);
    let num = error_numeric_code(body);
    if lower.contains("status 402")
        || num == Some(402)
        || is_quota_or_policy(&lower, code.as_deref())
    {
        Some(FallbackReason::QuotaOrPolicy)
    } else if lower.contains("status 401")
        || lower.contains("status 403")
        || matches!(num, Some(401 | 403))
        || matches!(
            code.as_deref(),
            Some("authentication_error" | "permission_denied")
        )
    {
        Some(FallbackReason::Authentication)
    } else if lower.contains("status 404")
        || num == Some(404)
        || matches!(
            code.as_deref(),
            Some("model_not_found" | "not_found_error" | "not_found")
        )
    {
        Some(FallbackReason::NotFound)
    } else if lower.contains("status 429")
        || lower.contains("status 500")
        || lower.contains("status 502")
        || lower.contains("status 503")
        || lower.contains("status 504")
        || matches!(num, Some(429 | 500..=599))
        || matches!(
            code.as_deref(),
            Some(
                "rate_limit_exceeded"
                    | "rate_limit_error"
                    | "resource_exhausted"
                    | "overloaded_error"
                    | "unavailable"
                    | "service_unavailable"
                    | "server_error"
                    | "internal"
                    | "deadline_exceeded"
            )
        )
    {
        Some(FallbackReason::RateLimitOrServer)
    } else {
        None
    }
}

fn classify_http_failure(status: u16, body: &str) -> Option<FallbackReason> {
    match status {
        402 => Some(FallbackReason::QuotaOrPolicy),
        401 | 403 => {
            let lower = body.to_ascii_lowercase();
            let code = error_code(body);
            if is_quota_or_policy(&lower, code.as_deref()) {
                Some(FallbackReason::QuotaOrPolicy)
            } else {
                Some(FallbackReason::Authentication)
            }
        }
        404 => Some(FallbackReason::NotFound),
        408 => Some(FallbackReason::Timeout),
        200..=299 => Some(FallbackReason::MalformedResponse),
        _ => None,
    }
}

/// Provider error text can echo request URLs or credentials from the
/// response body; it reaches the ledger, reports and logs.
fn diagnostic_error(e: ProviderError) -> ProviderError {
    use crate::redact::diagnostic;
    match e {
        ProviderError::Http(s) => ProviderError::Http(diagnostic(&s)),
        ProviderError::RetryExhausted(s) => ProviderError::RetryExhausted(diagnostic(&s)),
        ProviderError::BudgetExhausted => ProviderError::BudgetExhausted,
        ProviderError::ScriptExpectationFailed(s) => {
            ProviderError::ScriptExpectationFailed(diagnostic(&s))
        }
        ProviderError::Other(s) => ProviderError::Other(diagnostic(&s)),
        ProviderError::MissingKey(s) => ProviderError::MissingKey(diagnostic(&s)),
        ProviderError::Failure { reason, message } => ProviderError::Failure {
            reason,
            message: diagnostic(&message),
        },
    }
}

/// A ModelClient = adapter (wire format) + transport (I/O + retries).
pub struct HttpClient<A: ProtocolAdapter> {
    pub adapter: A,
    pub transport: HttpTransport,
}

#[async_trait::async_trait]
impl<A: ProtocolAdapter> super::ModelClient for HttpClient<A> {
    fn route_label(&self) -> String {
        self.adapter.label()
    }

    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<Completion, ProviderError> {
        self.transport.send(&self.adapter, messages, tools).await
    }

    async fn complete_capped(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        cap: ReasoningEffort,
    ) -> Result<Completion, ProviderError> {
        self.transport
            .send_capped(&self.adapter, messages, tools, Some(cap))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learned_adjustments_merge_without_weakening_or_copying_reasoning_or_retry_guards() {
        let mut learned = AttemptState::default();
        learned.merge_adjustments(&AttemptState {
            tokens_key: "max_completion_tokens".into(),
            drop_temperature: true,
            drop_reasoning: true,
            drop_cache_hint: true,
            drop_provider_state: true,
            drop_developer_role: true,
            sent_developer_role: true,
            drop_reasoning_items: true,
            sent_provider_state: true,
            sent_temperature: Some(true),
            sent_reasoning: Some(true),
            reasoning_cap: Some(ReasoningEffort::Low),
            sent_anthropic_budget: None,
            thinking_mode_retried: true,
            anthropic_budget_mode: None,
        });
        learned.merge_adjustments(&AttemptState::default());
        learned.merge_adjustments(&AttemptState {
            reasoning_cap: Some(ReasoningEffort::High),
            ..AttemptState::default()
        });
        assert_eq!(learned.tokens_key, "max_completion_tokens");
        assert!(learned.drop_temperature);
        assert!(!learned.drop_reasoning);
        assert!(learned.drop_cache_hint);
        assert!(learned.drop_provider_state);
        assert!(learned.drop_developer_role);
        assert!(!learned.sent_provider_state);
        assert!(!learned.sent_developer_role);
        assert_eq!(learned.reasoning_cap, None);
        assert!(!learned.thinking_mode_retried);

        let mut request = AttemptState {
            drop_reasoning: true,
            reasoning_cap: Some(ReasoningEffort::Low),
            ..AttemptState::default()
        };
        request.merge_adjustments(&learned);
        assert!(request.drop_reasoning);
        assert_eq!(request.reasoning_cap, Some(ReasoningEffort::Low));
        assert!(request.drop_temperature && request.drop_cache_hint && request.drop_provider_state);
        assert!(!request.sent_provider_state);
        assert_eq!(request.tokens_key, "max_completion_tokens");
    }

    #[test]
    fn join_endpoint_url_preserves_query_and_strips_duplicate_suffix() {
        assert_eq!(
            join_endpoint_url(
                "https://api.example.com/v1?api-version=2024-02-01",
                None,
                "/chat/completions"
            ),
            "https://api.example.com/v1/chat/completions?api-version=2024-02-01"
        );
        assert_eq!(
            join_endpoint_url(
                "https://api.anthropic.com/v1/?key=abc",
                Some("/v1"),
                "/v1/messages"
            ),
            "https://api.anthropic.com/v1/messages?key=abc"
        );
        assert_eq!(
            join_endpoint_url(
                "https://generativelanguage.googleapis.com/v1beta?key=abc",
                Some("/v1beta"),
                "/v1beta/models/gemini-2.5-pro:generateContent"
            ),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent?key=abc"
        );
    }

    #[test]
    fn detect_400_fallback_prefers_temperature_over_reasoning_and_respects_sent_flags() {
        let mut attempt = AttemptState {
            sent_temperature: Some(true),
            sent_reasoning: Some(true),
            ..AttemptState::default()
        };
        let p = detect_400_fallback(
            400,
            "Unsupported parameter: 'temperature' is not supported with this reasoning model",
            &mut attempt,
            &["reasoning", "reasoning_effort"],
            ReasoningEffort::High,
        );
        assert!(matches!(p, Some(Parse::RetrySameSlot(_))));
        assert!(attempt.drop_temperature);
        assert!(!attempt.drop_reasoning);

        // When temperature was not sent (e.g. Anthropic with thinking enabled),
        // mentioning temperature must not trigger a pointless temperature retry.
        let mut no_temp = AttemptState {
            sent_temperature: Some(false),
            sent_reasoning: Some(true),
            ..AttemptState::default()
        };
        let p = detect_400_fallback(
            400,
            "temperature may only be set to 1",
            &mut no_temp,
            &["thinking"],
            ReasoningEffort::High,
        );
        assert!(p.is_none());
        assert!(!no_temp.drop_temperature);
    }

    #[test]
    fn ensure_json_object_and_thinking_budget_headroom_and_wrapped_503() {
        assert_eq!(ensure_json_object(&Value::Null), serde_json::json!({}));
        assert_eq!(
            ensure_json_object(&serde_json::json!(42)),
            serde_json::json!({"_value": 42})
        );
        assert_eq!(reconcile_thinking_budget(1024, 512, 1024), (1024, 2048));
        assert_eq!(reconcile_thinking_budget(1024, 0, 1024), (1024, 2048));
        assert_eq!(reconcile_thinking_budget(16384, 4000, 1024), (2976, 6976));
        assert_eq!(
            wrapped_upstream_failure(
                r#"{"error":{"code":503,"status":"UNAVAILABLE","message":"Service temporarily unavailable"}}"#
            ),
            Some(FallbackReason::RateLimitOrServer)
        );
        assert_eq!(
            normalize_base_url(
                "https://gateway.example/v1?upstream=https://example.org/",
                Some("/v1")
            ),
            "https://gateway.example/?upstream=https://example.org/"
        );
        // Short ScopedSecret must not mask matching substrings.
        let _short = crate::redact::ScopedSecret::new("short");
        assert_eq!(crate::redact::text("short text"), "short text");
    }
}
