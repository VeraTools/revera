use super::http::{
    AttemptState, HttpClient, HttpRequestSpec, HttpTransport, Parse, ProtocolAdapter,
    detect_400_fallback, ensure_json_object, from_route_api_key, join_endpoint_url,
    normalize_base_url, parse_json_response, reconcile_thinking_budget, route_compat_key,
    route_headers,
};
use super::{ChatMessage, LedgerHandle, ProviderError, Role, ToolCall, ToolSpec, Usage};
use crate::config::{ModelRoute, ReasoningEffort};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Google AI (Gemini) generateContent adapter.
pub struct GeminiAdapter {
    route: ModelRoute,
    api_key: String,
    base: String,
    id_counter: Arc<AtomicU64>,
}

pub type GeminiClient = HttpClient<GeminiAdapter>;

impl GeminiAdapter {
    pub fn from_route(route: ModelRoute) -> Result<Self, ProviderError> {
        let api_key = from_route_api_key(&route)?;
        Ok(Self::with_api_key(route, api_key))
    }

    pub fn with_api_key(route: ModelRoute, api_key: String) -> Self {
        let api_key = api_key.trim().to_string();
        crate::redact::register(&api_key);
        let base = route
            .base_url
            .as_deref()
            .unwrap_or("https://generativelanguage.googleapis.com")
            .to_string();
        Self {
            route,
            api_key,
            base,
            id_counter: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn with_id_counter(mut self, counter: Arc<AtomicU64>) -> Self {
        self.id_counter = counter;
        self
    }

    fn normalized_model(&self) -> &str {
        self.route
            .model
            .strip_prefix("models/")
            .unwrap_or(&self.route.model)
    }

    fn normalized_base(&self) -> String {
        normalize_base_url(&self.base, Some("/v1beta"))
    }
}

impl HttpClient<GeminiAdapter> {
    pub fn new_gemini(
        route: ModelRoute,
        ledger: LedgerHandle,
        max_requests: u32,
        retries: u32,
        role: &str,
    ) -> Result<Self, ProviderError> {
        let timeout_secs = route.timeout_secs;
        let counter = ledger.gemini_call_counter();
        Ok(Self {
            adapter: GeminiAdapter::from_route(route)?.with_id_counter(counter),
            transport: HttpTransport::new(ledger, max_requests, retries, role, timeout_secs)?,
        })
    }
}

/// Gemini rejects a handful of JSON-schema keywords; strip them recursively.
fn strip_schema(v: &mut Value) {
    const BAD: [&str; 4] = ["additionalProperties", "$schema", "default", "examples"];
    match v {
        Value::Object(map) => {
            for k in BAD {
                map.remove(k);
            }
            for (_, vv) in map.iter_mut() {
                strip_schema(vv);
            }
        }
        Value::Array(a) => {
            for vv in a {
                strip_schema(vv);
            }
        }
        _ => {}
    }
}

fn contents(messages: &[ChatMessage]) -> (Vec<String>, Vec<Value>) {
    let mut system: Vec<String> = vec![];
    let mut out: Vec<Value> = vec![];
    let push = |role: &str, parts: Vec<Value>, out: &mut Vec<Value>| {
        if let Some(last) = out.last_mut()
            && last["role"] == role
            && let Some(a) = last["parts"].as_array_mut()
        {
            a.extend(parts);
            return;
        }
        out.push(json!({"role": role, "parts": parts}));
    };
    for m in messages {
        match m.role {
            Role::System => {
                if let Some(c) = &m.content {
                    system.push(c.clone());
                }
            }
            Role::User => {
                push(
                    "user",
                    vec![json!({"text": m.content.clone().unwrap_or_default()})],
                    &mut out,
                );
            }
            Role::Assistant => {
                let mut parts: Vec<Value> = vec![];
                // ordered per-part echo: each original text/functionCall part
                // rides back with its own thoughtSignature. Foreign shapes
                // fall through to the joined-content fallback below.
                if let Some(Value::Array(items)) = &m.provider_state {
                    for it in items {
                        match it["kind"].as_str() {
                            Some("text") => {
                                let mut p = json!({"text": it["text"]});
                                if it["thought"].as_bool() == Some(true) {
                                    p["thought"] = json!(true);
                                }
                                if let Some(sig) = it["signature"].as_str() {
                                    p["thoughtSignature"] = json!(sig);
                                }
                                parts.push(p);
                            }
                            Some("call") => {
                                let i = it["idx"].as_u64().unwrap_or(0) as usize;
                                if let Some(t) = m.tool_calls.get(i) {
                                    let mut p = json!({
                                        "functionCall": {
                                            "name": t.name,
                                            "args": ensure_json_object(&t.arguments),
                                        }
                                    });
                                    if let Some(sig) = it["signature"].as_str() {
                                        p["thoughtSignature"] = json!(sig);
                                    }
                                    parts.push(p);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if parts.is_empty() {
                    if let Some(c) = &m.content {
                        parts.push(json!({"text": c}));
                    }
                    // Calls replayed from another model carry no signature. Gemini 3
                    // rejects unsigned calls in the current turn; Google documents
                    // this sentinel for history transferred from other models.
                    for t in &m.tool_calls {
                        parts.push(json!({
                            "functionCall": {
                                "name": t.name,
                                "args": ensure_json_object(&t.arguments),
                            },
                            "thoughtSignature": "skip_thought_signature_validator"
                        }));
                    }
                }
                if !parts.is_empty() {
                    push("model", parts, &mut out);
                }
            }
            Role::Tool => {
                // tool result; Gemini has no call ids — the tool name was
                // preserved in ChatMessage.name (synthesized id "<name>-<idx>"
                // maps back by stripping the trailing -<idx>)
                let name = m
                    .name
                    .clone()
                    .or_else(|| {
                        m.tool_call_id
                            .as_deref()
                            .and_then(|id| id.rsplit_once('-').map(|(n, _)| n.to_string()))
                    })
                    .unwrap_or_default();
                let output = m.content.clone().unwrap_or_default();
                let response = serde_json::from_str::<Value>(&output)
                    .unwrap_or_else(|_| json!({"text": output}));
                push(
                    "user",
                    vec![
                        json!({"functionResponse": {"name": name, "response": {"content": response}}}),
                    ],
                    &mut out,
                );
            }
        }
    }
    (system, out)
}

impl GeminiAdapter {
    /// Effort `build()` maps to a thinking level/budget for this attempt
    /// state.
    fn effort(&self, attempt: &AttemptState) -> ReasoningEffort {
        super::http::capped_effort(self.route.reasoning.effort(), attempt)
    }

    fn gemini3_level(&self, attempt: &AttemptState) -> &'static str {
        match self.effort(attempt) {
            ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
            _ => "high",
        }
    }
}

impl ProtocolAdapter for GeminiAdapter {
    fn label(&self) -> String {
        format!(
            "gemini:{}",
            crate::config::identity_url(&self.normalized_base())
        )
    }

    fn compat_key(&self) -> String {
        route_compat_key("gemini", &self.normalized_base(), &self.route)
    }

    fn model(&self) -> &str {
        self.normalized_model()
    }

    fn requested_reasoning(&self) -> String {
        if self.route.reasoning.enabled() {
            self.route.reasoning.effort().as_str().to_string()
        } else {
            "none".into()
        }
    }

    fn effective_reasoning(&self, attempt: &AttemptState) -> String {
        if !self.route.reasoning.enabled() || attempt.drop_reasoning {
            "none".into()
        } else if self.normalized_model().starts_with("gemini-3") {
            self.gemini3_level(attempt).to_string()
        } else {
            self.effort(attempt).as_str().to_string()
        }
    }

    fn build(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        attempt: &mut AttemptState,
    ) -> Result<HttpRequestSpec, ProviderError> {
        let (system, contents) = contents(messages);
        let max_out = self.route.max_output_tokens as u64;
        let mut effective_max_out = max_out;
        let r = &self.route.reasoning;
        let model = self.normalized_model();
        let mut thinking_cfg: Option<Value> = None;
        if !attempt.drop_reasoning {
            if model.starts_with("gemini-3") {
                // gemini-3 takes a thinking level, not a token budget;
                // level models skip the budget/max reconcile
                if r.enabled() {
                    thinking_cfg = Some(json!({"thinkingLevel": self.gemini3_level(attempt)}));
                }
            } else if r.enabled() {
                // thinking budget counts toward maxOutputTokens — reconcile
                // like anthropic: clamp to max-1024 headroom, enforce model
                // minimum budget, and raise the cap when needed.
                let min_budget = if model.starts_with("gemini-2.5-pro") {
                    128
                } else {
                    0
                };
                let (b, eff_max) = reconcile_thinking_budget(
                    super::http::capped_budget(r.budget_tokens(), r.effort(), attempt),
                    max_out,
                    min_budget,
                );
                effective_max_out = eff_max;
                thinking_cfg = Some(json!({
                    "thinkingBudget": b,
                    "includeThoughts": false,
                }));
            } else if !model.starts_with("gemini-2.5-pro") {
                // 2.5-pro cannot disable thinking; others get budget 0
                thinking_cfg = Some(json!({"thinkingBudget": 0, "includeThoughts": false}));
            }
        }
        let mut generation_config = json!({"maxOutputTokens": effective_max_out});
        let send_temperature = !attempt.drop_temperature;
        attempt.sent_temperature = Some(send_temperature);
        if send_temperature {
            generation_config["temperature"] = json!(self.route.temperature);
        }
        attempt.sent_reasoning = Some(thinking_cfg.is_some());
        if let Some(t) = thinking_cfg {
            generation_config["thinkingConfig"] = t;
        }
        let mut body = json!({
            "contents": contents,
            "generationConfig": generation_config,
        });
        if !tools.is_empty() {
            let decls: Vec<Value> = tools
                .iter()
                .map(|t| {
                    let mut params = t.parameters.clone();
                    strip_schema(&mut params);
                    json!({"name": t.name, "description": t.description, "parameters": params})
                })
                .collect();
            body["tools"] = json!([{"functionDeclarations": decls}]);
        }
        if !system.is_empty() {
            body["systemInstruction"] = json!({"parts": [{"text": system.join("\n\n")}]});
        }
        let mut headers = vec![
            ("x-goog-api-key".to_string(), self.api_key.clone()),
            ("content-type".to_string(), "application/json".into()),
        ];
        headers.extend(route_headers(&self.route));
        Ok(HttpRequestSpec {
            url: join_endpoint_url(
                &self.base,
                Some("/v1beta"),
                &format!("/v1beta/models/{model}:generateContent"),
            ),
            headers,
            body,
        })
    }

    fn parse(&self, status: u16, body: &str, attempt: &mut AttemptState) -> Parse {
        if let Some(p) = detect_400_fallback(
            status,
            body,
            attempt,
            &["thinking"],
            self.route.reasoning.effort(),
        ) {
            return p;
        }
        let parsed = match parse_json_response(status, body) {
            Ok(p) => p,
            Err(err) => return Parse::Err(err),
        };
        let u = &parsed["usageMetadata"];
        let usage = Usage {
            prompt_tokens: u["promptTokenCount"].as_u64().unwrap_or(0),
            completion_tokens: u["candidatesTokenCount"].as_u64().unwrap_or(0),
            cached_prompt_tokens: u["cachedContentTokenCount"].as_u64().unwrap_or(0),
            cache_write_tokens: 0,
            reasoning_tokens: u["thoughtsTokenCount"].as_u64().unwrap_or(0),
        };
        let mut text_parts: Vec<String> = vec![];
        let mut calls = vec![];
        let mut state_parts: Vec<Value> = vec![];
        if let Some(parts) = parsed["candidates"][0]["content"]["parts"].as_array() {
            for p in parts {
                let sig = p["thoughtSignature"].as_str().map(|v| v.to_string());
                let is_thought = p["thought"].as_bool() == Some(true);
                if let Some(t) = p["text"].as_str() {
                    if is_thought {
                        if sig.is_some() {
                            state_parts.push(json!({
                                "kind": "text",
                                "text": t,
                                "thought": true,
                                "signature": sig,
                            }));
                        }
                    } else {
                        text_parts.push(t.to_string());
                        state_parts.push(json!({
                            "kind": "text", "text": t, "signature": sig,
                        }));
                    }
                }
                if let Some(fc) = p.get("functionCall") {
                    let name = fc["name"].as_str().unwrap_or("").trim().to_string();
                    if name.is_empty() {
                        return Parse::UnusableReply(
                            ProviderError::Other(
                                "malformed functionCall in response: missing name".into(),
                            ),
                            usage,
                        );
                    }
                    state_parts.push(json!({
                        "kind": "call",
                        "idx": calls.len(),
                        "signature": sig,
                    }));
                    let idx = self.id_counter.fetch_add(1, Ordering::Relaxed);
                    calls.push(ToolCall {
                        id: format!("{name}-{idx}"),
                        name,
                        arguments: fc["args"].clone(),
                    });
                }
            }
        }
        let has_text = text_parts.iter().any(|t| !t.trim().is_empty());
        if calls.is_empty() && !has_text {
            let mut sanitized = parsed.clone();
            if let Some(candidates) = sanitized
                .get_mut("candidates")
                .and_then(Value::as_array_mut)
            {
                for cand in candidates {
                    if let Some(parts) = cand
                        .pointer_mut("/content/parts")
                        .and_then(Value::as_array_mut)
                    {
                        parts.retain(|p| p["thought"].as_bool() != Some(true));
                    }
                }
            }
            return Parse::ErrWithUsage(
                ProviderError::Other(format!(
                    "no candidates[0].content.parts in response: {}",
                    crate::text::excerpt_bytes(&sanitized.to_string(), 500)
                )),
                usage,
            );
        }
        // keep an ordered per-part record only when a signature was
        // actually returned; otherwise preserve the joined-text echo
        let provider_state = if state_parts.iter().any(|p| !p["signature"].is_null()) {
            Some(Value::Array(state_parts))
        } else {
            None
        };
        Parse::Ok(
            ChatMessage {
                role: Role::Assistant,
                content: if text_parts.is_empty() {
                    None
                } else {
                    Some(text_parts.join("\n"))
                },
                tool_calls: calls,
                tool_call_id: None,
                name: None,
                provider_state,
            },
            usage,
        )
    }
}
