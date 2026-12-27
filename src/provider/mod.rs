pub mod anthropic;
pub mod fallback;
pub mod gemini;
pub mod http;
pub mod openai_chat;
pub mod openai_responses;
pub mod probe;
pub mod scripted;

use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// Opaque adapter-owned state echoed back verbatim on the next turn
    /// (reasoning items, thinking blocks, thoughtSignatures). Only the
    /// adapter that produced it interprets it; foreign shapes are ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_state: Option<serde_json::Value>,
}

impl ChatMessage {
    pub fn system(s: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: Some(s.into()),
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
            provider_state: None,
        }
    }
    pub fn user(s: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: Some(s.into()),
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
            provider_state: None,
        }
    }
    pub fn tool(
        id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: Role::Tool,
            content: Some(content.into()),
            tool_calls: vec![],
            tool_call_id: Some(id.into()),
            name: Some(name.into()),
            provider_state: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Prompt tokens served from the provider's cache; included in prompt_tokens.
    #[serde(default)]
    pub cached_prompt_tokens: u64,
    /// Prompt tokens written to the provider's cache.
    #[serde(default)]
    pub cache_write_tokens: u64,
    /// Reasoning/thinking tokens, where the provider reports them.
    pub reasoning_tokens: u64,
}

/// Cached prompt fraction, or None when the prompt usage is unavailable.
pub fn cache_hit_rate(cached: u64, prompt: u64) -> Option<f64> {
    (prompt > 0).then_some(cached as f64 / prompt as f64)
}

#[derive(Debug, Clone)]
pub struct Completion {
    pub message: ChatMessage,
    pub usage: Usage,
    pub model: String,
    pub latency_ms: u64,
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("model request failed: {0}")]
    Http(String),
    #[error("rate limited / server error after retries: {0}")]
    RetryExhausted(String),
    #[error("request budget exhausted (run_max_requests)")]
    BudgetExhausted,
    #[error("scripted expectation failed: {0}")]
    ScriptExpectationFailed(String),
    #[error("provider error: {0}")]
    Other(String),
    #[error("api_key_env {0} is not set (or empty)")]
    MissingKey(String),
    #[error("model request failed ({reason}): {message}")]
    Failure {
        reason: FallbackReason,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    RateLimitOrServer,
    Authentication,
    QuotaOrPolicy,
    NotFound,
    Timeout,
    Transport,
    MalformedResponse,
    MissingKey,
}

impl std::fmt::Display for FallbackReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = serde_json::to_value(self).map_err(|_| std::fmt::Error)?;
        f.write_str(value.as_str().ok_or(std::fmt::Error)?)
    }
}

impl ProviderError {
    pub fn fallback_reason(&self) -> Option<FallbackReason> {
        match self {
            Self::RetryExhausted(_) => Some(FallbackReason::RateLimitOrServer),
            Self::MissingKey(_) => Some(FallbackReason::MissingKey),
            Self::Failure { reason, .. } => Some(*reason),
            _ => None,
        }
    }

    /// Why a model call failed and what to do next, for reports and public
    /// comments. Static text only: the error message can quote the provider.
    pub fn public_reason(&self) -> &'static str {
        match self.fallback_reason() {
            Some(FallbackReason::Authentication) => {
                "authentication failed (401/403); check the API key and its access to the model"
            }
            Some(FallbackReason::NotFound) => {
                "model or endpoint not found (404); check the model ID, and that base_url includes /v1 for OpenAI-compatible endpoints"
            }
            Some(FallbackReason::Transport) => {
                "connection failed; check base_url and that the endpoint is reachable"
            }
            Some(FallbackReason::Timeout) => {
                "model request timed out; rerun, or raise the route's timeout_secs"
            }
            Some(FallbackReason::RateLimitOrServer) => {
                "rate limited or provider server error after retries; rerun later"
            }
            Some(FallbackReason::QuotaOrPolicy) => {
                "refused for quota, billing or usage policy; check the provider account"
            }
            Some(FallbackReason::MalformedResponse) => {
                "unusable model response; check that base_url is the API endpoint, and see the run log"
            }
            Some(FallbackReason::MissingKey) => {
                "API key not set; export the variable named by api_key_env"
            }
            None if matches!(self, Self::BudgetExhausted) => {
                "request budget exhausted (budget.run_max_requests)"
            }
            None => "model request failed; see the run log",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FallbackEvent {
    pub role: String,
    pub from_model: String,
    pub to_model: String,
    pub reason: FallbackReason,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnavailableRoute {
    pub role: String,
    pub model: String,
    pub reason: FallbackReason,
}

#[derive(Debug, Clone, Default)]
pub struct LedgerEntry {
    /// Pipeline role this request served ("investigator", "validator",
    /// "lead", a worker/scout focus name, ...).
    pub role: String,
    pub route: String,
    pub model: String,
    /// Reasoning effort the route was configured with ("none" when off).
    pub requested_reasoning: String,
    /// Reasoning effort actually sent on the wire after fallbacks
    /// ("none" when reasoning was dropped or disabled).
    pub effective_reasoning: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub cache_write_tokens: u64,
    pub latency_ms: u64,
    pub retries: u32,
    pub error: Option<String>,
    /// The error is about a reply the model did send.
    pub unusable_reply: bool,
    pub reasoning_tokens: u64,
}

#[derive(Debug, Default)]
pub struct RunLedger {
    pub entries: Vec<LedgerEntry>,
    /// In-flight reservations (requests sent but not yet recorded).
    pub reserved: u32,
    pub fallback_events: Vec<FallbackEvent>,
    pub unavailable_routes: Vec<UnavailableRoute>,
    /// Shared by clients recreated for the same role (e.g. each validator candidate).
    pub fallback_positions: std::collections::HashMap<String, Arc<std::sync::atomic::AtomicUsize>>,
    /// Route-scoped compatibility adjustments confirmed by a usable success,
    /// shared across recreated clients (e.g. per-candidate validators).
    pub learned_compat: std::collections::HashMap<(String, String), http::LearnedCompat>,
    /// Shared counter for Gemini synthesized tool call IDs so fallback Gemini
    /// adapters in the same run never collide on `<tool>-0`.
    pub gemini_call_counter: Arc<std::sync::atomic::AtomicU64>,
}

#[derive(Debug, Clone, Default)]
pub struct LedgerHandle(pub Arc<Mutex<RunLedger>>);

impl LedgerHandle {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn record(&self, e: LedgerEntry) {
        let mut g = self.0.lock().unwrap();
        g.reserved = g.reserved.saturating_sub(1);
        g.entries.push(e);
    }
    /// Record an entry that never held a `try_reserve` slot (e.g. offline scripted client).
    pub fn record_unreserved(&self, e: LedgerEntry) {
        let mut g = self.0.lock().unwrap();
        g.entries.push(e);
    }
    /// Atomically reserve a request slot; false when the budget is spent.
    /// Every HTTP attempt (incl. retries and the max_completion_tokens
    /// fallback) must hold a reservation.
    pub fn try_reserve(&self, max_requests: u32) -> bool {
        let mut g = self.0.lock().unwrap();
        let used = g.entries.len() as u32 + g.reserved;
        if used >= max_requests {
            return false;
        }
        g.reserved += 1;
        true
    }
    /// Release a reservation without recording (e.g. request build failure).
    pub fn release(&self) {
        let mut g = self.0.lock().unwrap();
        g.reserved = g.reserved.saturating_sub(1);
    }
    pub fn learned_compat(&self, route: &str, model: &str) -> http::LearnedCompat {
        let g = self.0.lock().unwrap();
        g.learned_compat
            .get(&(route.to_string(), model.to_string()))
            .cloned()
            .unwrap_or_default()
    }
    pub fn merge_learned_compat(&self, route: &str, model: &str, update: &http::LearnedCompat) {
        let mut g = self.0.lock().unwrap();
        g.learned_compat
            .entry((route.to_string(), model.to_string()))
            .or_default()
            .merge(update);
    }
    pub fn gemini_call_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.0.lock().unwrap().gemini_call_counter.clone()
    }
    pub fn request_count(&self) -> u32 {
        self.0.lock().unwrap().entries.len() as u32
    }
    /// (requests, prompt_tokens, completion_tokens, reasoning_tokens)
    pub fn totals(&self) -> (u64, u64, u64, u64) {
        let g = self.0.lock().unwrap();
        let r = g.entries.len() as u64;
        let p = g.entries.iter().map(|e| e.prompt_tokens).sum();
        let c = g.entries.iter().map(|e| e.completion_tokens).sum();
        let re = g.entries.iter().map(|e| e.reasoning_tokens).sum();
        (r, p, c, re)
    }
}

/// Joins consecutive user messages, for servers whose chat templates require
/// user and assistant turns to alternate.
pub(crate) fn join_user_runs(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    for m in messages {
        if m.role == Role::User
            && let Some(last) = out.last_mut()
            && last.role == Role::User
        {
            let text = last.content.get_or_insert_default();
            text.push_str("\n\n");
            text.push_str(m.content.as_deref().unwrap_or_default());
        } else {
            out.push(m.clone());
        }
    }
    out
}

#[async_trait::async_trait]
pub trait ModelClient: Send + Sync {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
    ) -> Result<Completion, ProviderError>;
    /// Like `complete`, with the reasoning effort for this one call capped
    /// at `cap` (the agent's wrap-up turn uses this so it finishes inside
    /// the time budget). Clients without a reasoning knob ignore the cap.
    async fn complete_capped(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        cap: crate::config::ReasoningEffort,
    ) -> Result<Completion, ProviderError> {
        let _ = cap;
        self.complete(messages, tools).await
    }
    fn route_label(&self) -> String;
}
