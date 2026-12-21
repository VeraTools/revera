use super::{
    ChatMessage, Completion, FallbackReason, LedgerEntry, LedgerHandle, ProviderError, ToolSpec,
    Usage,
};
use crate::config::{ModelRoute, ReasoningEffort};
use crate::timeutil::{OffsetDateTime, now_utc, parse_rfc2822};
use serde_json::Value;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Stable id for this process run, used by routes that set `session_header`
/// (e.g. OpenCode Go's `x-opencode-session`).
fn run_session_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// Headers shared by all four HTTP adapters: the route's extra_headers plus
/// its `session_header` carrying the per-run id.
pub fn route_headers(route: &ModelRoute) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = route
        .extra_headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    if let Some(name) = &route.session_header {
        headers.push((name.clone(), run_session_id().to_string()));
    }
    headers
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
    /// Per-attempt marker: true only when `build()` actually emitted prior
    /// opaque `provider_state` items in the outbound payload.
    pub sent_provider_state: bool,
    /// After a 400 that rejected the requested effort, cap subsequent
    /// attempts to this level before falling back to dropping reasoning.
    pub reasoning_cap: Option<ReasoningEffort>,
    /// An Anthropic thinking-mode rejection was already retried in the other mode.
    pub thinking_mode_retried: bool,
}

impl Default for AttemptState {
    fn default() -> Self {
        Self {
            tokens_key: "max_tokens".into(),
            drop_temperature: false,
            drop_reasoning: false,
            drop_cache_hint: false,
            drop_provider_state: false,
            sent_provider_state: false,
            reasoning_cap: None,
            thinking_mode_retried: false,
        }
    }
}

impl AttemptState {
    /// Merge rejected-field and encrypted-state compatibility adjustments: token
    /// key, temperature, cache hints, and dropping un-decryptable provider state.
    /// Reasoning fallbacks and retry guards stay per-request and are never copied.
    fn merge_adjustments(&mut self, other: &Self) {
        if other.tokens_key == "max_completion_tokens" {
            self.tokens_key.clone_from(&other.tokens_key);
        }
        self.drop_temperature |= other.drop_temperature;
        self.drop_cache_hint |= other.drop_cache_hint;
        self.drop_provider_state |= other.drop_provider_state;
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
    /// Fatal parse/HTTP error.
    Err(ProviderError),
}

/// Shared 400 fallback detection for reasoning/thinking fields and
/// temperature (reasoning models reject it). Returns Some(RetrySameSlot)
/// after mutating `attempt`, else None. `reason_keys` are the wire
/// spellings the protocol uses (e.g. &["reasoning"], &["thinking"]).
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
    if !attempt.drop_reasoning && reason_keys.iter().any(|k| body.contains(k)) {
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
    if !attempt.drop_temperature && body.contains("temperature") {
        attempt.drop_temperature = true;
        return Some(Parse::RetrySameSlot(
            "400: retrying without temperature".into(),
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

const MAX_RETRY_AFTER_SECS: f64 = 60.0;

/// Per-request ledger identity, captured once per `send()` call.
struct Telemetry {
    label: String,
    model: String,
    requested: String,
}

/// Shared attempt loop: ledger reservation per attempt, 429/5xx + transient
/// retry with Retry-After + exponential backoff + jitter, ledger entries for
/// every attempt (success and failure), latency accounting.
pub struct HttpTransport {
    pub http: reqwest::Client,
    pub ledger: LedgerHandle,
    pub max_requests: u32,
    pub retries: u32,
    /// Pipeline role recorded on every ledger entry.
    pub role: String,
    /// Client-local rejected-field adjustments confirmed by a usable success.
    /// Reasoning drops and caps are never learned across requests.
    learned: Mutex<AttemptState>,
}

impl HttpTransport {
    pub fn new(
        ledger: LedgerHandle,
        max_requests: u32,
        retries: u32,
        role: &str,
        timeout_secs: u64,
    ) -> Result<Self, ProviderError> {
        let http = crate::tls::with_bundled_roots(reqwest::Client::builder())
            .user_agent(concat!("revera/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .map_err(|e| ProviderError::Other(e.to_string()))?;
        Ok(Self {
            http,
            ledger,
            max_requests,
            retries,
            role: role.to_string(),
            learned: Mutex::new(AttemptState::default()),
        })
    }

    fn record(&self, tel: &Telemetry, effective_reasoning: &str, e: LedgerEntry) {
        self.ledger.record(LedgerEntry {
            role: self.role.clone(),
            route: tel.label.clone(),
            model: tel.model.clone(),
            requested_reasoning: tel.requested.clone(),
            effective_reasoning: effective_reasoning.to_string(),
            ..e
        });
    }

    fn backoff(attempt: u32) -> Duration {
        let backoff = 0.5 * 2f64.powi(attempt.saturating_sub(1) as i32);
        Duration::from_secs_f64(backoff.min(MAX_RETRY_AFTER_SECS))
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
        let mut attempt = AttemptState {
            reasoning_cap: cap,
            ..AttemptState::default()
        };
        let mut pending = AttemptState::default();
        let mut retries_used = 0u32;
        let start = Instant::now();
        loop {
            // reserve a slot for every HTTP attempt, including retries and
            // same-slot fallbacks
            if !self.ledger.try_reserve(self.max_requests) {
                return Err(ProviderError::BudgetExhausted);
            }
            // Also pick up adjustments learned while this request was in flight.
            attempt.merge_adjustments(&self.learned.lock().unwrap());
            let spec = match adapter.build(messages, tools, &mut attempt) {
                Ok(s) => s,
                Err(e) => {
                    self.ledger.release();
                    let e = diagnostic_error(e);
                    self.record(
                        &tel,
                        &adapter.effective_reasoning(&attempt),
                        LedgerEntry {
                            latency_ms: start.elapsed().as_millis() as u64,
                            retries: retries_used,
                            error: Some(e.to_string()),
                            ..Default::default()
                        },
                    );
                    return Err(e);
                }
            };
            // effort actually sent on this attempt; captured right after
            // build() so later parse-time mutations don't rewrite history
            let effective = adapter.effective_reasoning(&attempt);
            let mut body = spec.body.clone();
            crate::redact::json(&mut body);
            let mut headers = reqwest::header::HeaderMap::new();
            let mut header_err = None;
            for (k, v) in &spec.headers {
                let name = match reqwest::header::HeaderName::from_bytes(k.as_bytes()) {
                    Ok(n) => n,
                    Err(e) => {
                        header_err = Some(ProviderError::Other(format!(
                            "invalid header name {k:?}: {e}"
                        )));
                        break;
                    }
                };
                let value = match reqwest::header::HeaderValue::from_str(v.trim()) {
                    Ok(val) => val,
                    Err(e) => {
                        header_err = Some(ProviderError::Other(format!(
                            "invalid header value for {k:?}: {e}"
                        )));
                        break;
                    }
                };
                headers.insert(name, value);
            }
            if let Some(e) = header_err {
                self.ledger.release();
                let e = diagnostic_error(e);
                self.record(
                    &tel,
                    &effective,
                    LedgerEntry {
                        latency_ms: start.elapsed().as_millis() as u64,
                        retries: retries_used,
                        error: Some(e.to_string()),
                        ..Default::default()
                    },
                );
                return Err(e);
            }
            let req = self.http.post(&spec.url).json(&body).headers(headers);
            // A proxy that sends headers early (keepalive) leaves the wait in
            // the body read: a 2xx or 400 body that never arrives is a
            // transport error (400 relies on the body to classify upstream or
            // field errors); other error statuses keep their status handling.
            let result = match req.send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let retry_after = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|h| h.to_str().ok())
                        .map(str::to_string);
                    match resp.text().await {
                        Ok(text) => Ok((status, retry_after, text)),
                        Err(e) if (200..300).contains(&status) || status == 400 => {
                            Err((Some(status), e))
                        }
                        Err(_) => Ok((status, retry_after, String::new())),
                    }
                }
                Err(e) => Err((None, e)),
            };
            match result {
                Ok((status, retry_after, text)) => {
                    if status == 429 || status >= 500 {
                        if retries_used < self.retries {
                            self.record(
                                &tel,
                                &effective,
                                LedgerEntry {
                                    latency_ms: start.elapsed().as_millis() as u64,
                                    error: Some(format!("HTTP {status} (will retry)")),
                                    ..Default::default()
                                },
                            );
                            retries_used += 1;
                            let d =
                                Self::retry_delay(retry_after.as_deref(), retries_used, now_utc());
                            tokio::time::sleep(d).await;
                            continue;
                        }
                        let err = diagnostic_error(ProviderError::RetryExhausted(format!(
                            "HTTP {status}: {}",
                            crate::text::excerpt_bytes(&text, 400)
                        )));
                        self.record(
                            &tel,
                            &effective,
                            LedgerEntry {
                                latency_ms: start.elapsed().as_millis() as u64,
                                retries: retries_used,
                                error: Some(err.to_string()),
                                ..Default::default()
                            },
                        );
                        return Err(err);
                    }
                    if status == 400
                        && let Some(reason) = wrapped_upstream_failure(&text)
                    {
                        let err = diagnostic_error(ProviderError::Failure {
                            reason,
                            message: format!(
                                "HTTP 400: {}",
                                crate::text::excerpt_bytes(&text, 400)
                            ),
                        });
                        self.record(
                            &tel,
                            &effective,
                            LedgerEntry {
                                latency_ms: start.elapsed().as_millis() as u64,
                                retries: retries_used,
                                error: Some(err.to_string()),
                                ..Default::default()
                            },
                        );
                        return Err(err);
                    }
                    let parsed = match adapter.parse(status, &text, &mut attempt) {
                        Parse::Ok(message, _)
                            if message.tool_calls.is_empty()
                                && message
                                    .content
                                    .as_deref()
                                    .is_none_or(|s| s.trim().is_empty()) =>
                        {
                            Parse::Err(ProviderError::Other("empty provider response".into()))
                        }
                        parsed => parsed,
                    };
                    match parsed {
                        Parse::Ok(message, usage) => {
                            self.learned.lock().unwrap().merge_adjustments(&pending);
                            let latency = start.elapsed().as_millis() as u64;
                            self.record(
                                &tel,
                                &effective,
                                LedgerEntry {
                                    prompt_tokens: usage.prompt_tokens,
                                    completion_tokens: usage.completion_tokens,
                                    cached_prompt_tokens: usage.cached_prompt_tokens,
                                    cache_write_tokens: usage.cache_write_tokens,
                                    reasoning_tokens: usage.reasoning_tokens,
                                    latency_ms: latency,
                                    retries: retries_used,
                                    error: None,
                                    ..Default::default()
                                },
                            );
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
                                pending.merge_adjustments(&attempt);
                            }
                            self.record(
                                &tel,
                                &effective,
                                LedgerEntry {
                                    latency_ms: start.elapsed().as_millis() as u64,
                                    error: Some(reason),
                                    ..Default::default()
                                },
                            );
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
                            self.record(
                                &tel,
                                &effective,
                                LedgerEntry {
                                    latency_ms: start.elapsed().as_millis() as u64,
                                    retries: retries_used,
                                    error: Some(e.to_string()),
                                    ..Default::default()
                                },
                            );
                            return Err(e);
                        }
                    }
                }
                Err((failed_status, e)) => {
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
                        self.record(
                            &tel,
                            &effective,
                            LedgerEntry {
                                latency_ms: start.elapsed().as_millis() as u64,
                                error: Some(format!("{message} (will retry)")),
                                ..Default::default()
                            },
                        );
                        retries_used += 1;
                        tokio::time::sleep(Self::retry_delay(None, retries_used, now_utc())).await;
                        continue;
                    }
                    let err = diagnostic_error(ProviderError::Failure { reason, message });
                    self.record(
                        &tel,
                        &effective,
                        LedgerEntry {
                            latency_ms: start.elapsed().as_millis() as u64,
                            retries: retries_used,
                            error: Some(err.to_string()),
                            ..Default::default()
                        },
                    );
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

fn wrapped_upstream_failure(body: &str) -> Option<FallbackReason> {
    let lower = body.to_ascii_lowercase();
    let code = error_code(body);
    if lower.contains("status 402") || is_quota_or_policy(&lower, code.as_deref()) {
        Some(FallbackReason::QuotaOrPolicy)
    } else if lower.contains("status 401") || lower.contains("status 403") {
        Some(FallbackReason::Authentication)
    } else if lower.contains("status 404") || code.as_deref() == Some("model_not_found") {
        Some(FallbackReason::NotFound)
    } else if lower.contains("status 429") || code.as_deref() == Some("rate_limit_exceeded") {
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
            sent_provider_state: true,
            reasoning_cap: Some(ReasoningEffort::Low),
            thinking_mode_retried: true,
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
        assert!(!learned.sent_provider_state);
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
}
