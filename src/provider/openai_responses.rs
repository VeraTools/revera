use super::http::{
    AttemptState, HttpClient, HttpRequestSpec, HttpTransport, Parse, ProtocolAdapter,
    capped_effort, detect_400_fallback, from_route_api_key, join_endpoint_url, parse_json_response,
    route_compat_key, route_headers,
};
use super::{
    ChatMessage, LedgerHandle, ProviderError, Role, ToolCall, ToolSpec, Usage, join_user_runs,
};
use crate::config::{ModelRoute, ReasoningEffort};
use serde_json::{Value, json};

/// OpenAI Responses API adapter (POST {base}/responses).
pub struct OpenAiResponsesAdapter {
    route: ModelRoute,
    api_key: String,
    base: String,
    cache_key: Option<String>,
    // A later turn replays the same transcript. Suppress only the rejected
    // item on this client, without changing other clients' capabilities.
    dangling_id: std::sync::Mutex<Option<String>>,
}

pub type OpenAiResponsesClient = HttpClient<OpenAiResponsesAdapter>;

impl OpenAiResponsesAdapter {
    pub fn from_route(route: ModelRoute) -> Result<Self, ProviderError> {
        let api_key = from_route_api_key(&route)?;
        Ok(Self::with_api_key(route, api_key))
    }

    pub fn with_api_key(route: ModelRoute, api_key: String) -> Self {
        let api_key = api_key.trim().to_string();
        crate::redact::register(&api_key);
        let base = route.base_url.as_deref().unwrap_or("").to_string();
        Self {
            route,
            api_key,
            base,
            cache_key: None,
            dangling_id: Default::default(),
        }
    }

    pub fn with_cache_key(mut self, cache_key: Option<String>) -> Self {
        self.cache_key = cache_key;
        self
    }

    /// Effort `build()` emits for this attempt state.
    fn effort(&self, attempt: &AttemptState) -> ReasoningEffort {
        capped_effort(self.route.reasoning.effort(), attempt)
    }
}

impl HttpClient<OpenAiResponsesAdapter> {
    pub fn new_responses_with_cache_key(
        route: ModelRoute,
        ledger: LedgerHandle,
        max_requests: u32,
        retries: u32,
        role: &str,
        cache_key: Option<String>,
    ) -> Result<Self, ProviderError> {
        let timeout_secs = route.timeout_secs;
        Ok(Self {
            adapter: OpenAiResponsesAdapter::from_route(route)?.with_cache_key(cache_key),
            transport: HttpTransport::new(ledger, max_requests, retries, role, timeout_secs)?,
        })
    }
}

fn reasoning_items(state: &Option<Value>) -> impl Iterator<Item = &Value> {
    state
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item["type"].as_str() == Some("reasoning"))
}

/// Whether the system prompt goes in a `developer` message at the start of
/// `input`. OpenAI places `instructions` after `input` from GPT-6.2 on, where
/// they are never cached. Other servers keep `instructions`: some reject the
/// `developer` role, and Ollama drops such messages without an error. Local
/// models are often aliased to GPT-3.5 or GPT-4 names, so those don't count.
fn takes_developer_role(base: &str, model: &str) -> bool {
    let host = url::Url::parse(base)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default();
    let model = model.rsplit('/').next().unwrap_or(model);
    host == "api.openai.com"
        || host.ends_with(".api.openai.com")
        || host.ends_with(".openai.azure.com")
        || (model.starts_with("gpt-")
            && !["gpt-oss", "gpt-3", "gpt-4"]
                .iter()
                .any(|local| model.starts_with(local)))
}

/// Responses API `input`: system -> returned separately; user/assistant
/// text -> {role, content:[{type: input_text|output_text}]}; assistant tool
/// calls -> function_call items; tool results -> function_call_output items.
/// Returns `(system, input, emitted_provider_state)`.
fn to_input(
    messages: &[ChatMessage],
    drop_provider_state: bool,
    drop_reasoning: bool,
) -> (Vec<String>, Vec<Value>, bool) {
    let mut system: Vec<String> = vec![];
    let mut out: Vec<Value> = vec![];
    let mut sent_provider_state = false;
    for m in messages {
        match m.role {
            Role::System => {
                if let Some(c) = &m.content {
                    system.push(c.clone());
                }
            }
            Role::User => {
                out.push(json!({
                    "role": "user",
                    "content": [{"type": "input_text", "text": m.content.clone().unwrap_or_default()}],
                }));
            }
            Role::Assistant => {
                let has_following = m.content.is_some() || !m.tool_calls.is_empty();
                // Reasoning items must precede this turn's assistant message
                // and/or function_call items (matching OpenAI's output order
                // and avoiding dangling reasoning items on nudged text turns).
                if !drop_provider_state && !drop_reasoning && has_following {
                    for item in reasoning_items(&m.provider_state) {
                        out.push(item.clone());
                        sent_provider_state = true;
                    }
                }
                if let Some(c) = &m.content {
                    out.push(json!({
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": c}],
                    }));
                }
                for t in &m.tool_calls {
                    out.push(json!({
                        "type": "function_call",
                        "call_id": t.id,
                        "name": t.name,
                        "arguments": t.arguments.to_string(),
                    }));
                }
            }
            Role::Tool => {
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": m.tool_call_id.clone().unwrap_or_default(),
                    "output": m.content.clone().unwrap_or_default(),
                }));
            }
        }
    }
    (system, out, sent_provider_state)
}

impl ProtocolAdapter for OpenAiResponsesAdapter {
    fn label(&self) -> String {
        format!(
            "openai-responses:{}",
            crate::config::identity_url(&self.base)
        )
    }

    fn compat_key(&self) -> String {
        route_compat_key("openai-responses", &self.base, &self.route)
    }

    fn model(&self) -> &str {
        &self.route.model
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
        let developer_role =
            !attempt.drop_developer_role && takes_developer_role(&self.base, &self.route.model);
        let joined;
        let messages = if developer_role {
            messages
        } else {
            joined = join_user_runs(messages);
            &joined
        };
        let (system, mut input, sent_provider_state) = to_input(
            messages,
            attempt.drop_provider_state || attempt.drop_reasoning_items,
            attempt.drop_reasoning,
        );
        attempt.sent_provider_state = sent_provider_state;
        if sent_provider_state && let Some(id) = self.dangling_id.lock().unwrap().as_deref() {
            input.retain(|item| item["type"] != "reasoning" || item["id"] != id);
            attempt.sent_provider_state = input.iter().any(|item| item["type"] == "reasoning");
        }
        let system = system.join("\n\n");
        attempt.sent_developer_role = developer_role && !system.is_empty();
        if attempt.sent_developer_role {
            input.insert(
                0,
                json!({
                    "role": "developer",
                    "content": [{"type": "input_text", "text": system}],
                }),
            );
        }
        let mut body = json!({
            "model": self.route.model,
            "input": input,
            "max_output_tokens": self.route.max_output_tokens,
            "store": false,
        });
        if !tools.is_empty() {
            let tool_specs: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                        "strict": false,
                    })
                })
                .collect();
            body["tools"] = Value::Array(tool_specs);
            body["tool_choice"] = json!("auto");
        }
        if self.route.cache
            && !attempt.drop_cache_hint
            && let Some(cache_key) = &self.cache_key
        {
            body["prompt_cache_key"] = json!(cache_key);
        }
        if !system.is_empty() && !attempt.sent_developer_role {
            body["instructions"] = json!(system);
        }
        let send_temperature = !attempt.drop_temperature;
        attempt.sent_temperature = Some(send_temperature);
        if send_temperature {
            body["temperature"] = json!(self.route.temperature);
        }
        let r = &self.route.reasoning;
        let send_reasoning = r.enabled() && !attempt.drop_reasoning;
        attempt.sent_reasoning = Some(send_reasoning);
        if send_reasoning {
            body["reasoning"] = json!({"effort": self.effort(attempt).as_str()});
            if !attempt.drop_provider_state {
                body["include"] = json!(["reasoning.encrypted_content"]);
            }
        }
        let mut headers = vec![
            (
                "authorization".to_string(),
                format!("Bearer {}", self.api_key),
            ),
            ("content-type".to_string(), "application/json".into()),
        ];
        headers.extend(route_headers(&self.route));
        Ok(HttpRequestSpec {
            url: join_endpoint_url(&self.base, None, "/responses"),
            headers,
            body,
        })
    }

    fn parse(&self, status: u16, body: &str, attempt: &mut AttemptState) -> Parse {
        if status == 400
            && self.route.cache
            && !attempt.drop_cache_hint
            && self.cache_key.is_some()
            && body.contains("prompt_cache_key")
        {
            attempt.drop_cache_hint = true;
            return Parse::RetrySameSlot("400: retrying without prompt cache hint".into());
        }
        if status == 400 && attempt.sent_developer_role {
            let lower = body.to_ascii_lowercase();
            if lower.contains("role")
                && ["developer", "unexpected", "alternat"]
                    .iter()
                    .any(|word| lower.contains(word))
            {
                attempt.drop_developer_role = true;
                return Parse::RetrySameSlot("400: retrying without the developer role".into());
            }
        }
        if status == 400 && attempt.sent_provider_state {
            let lower = body.to_ascii_lowercase();
            if !attempt.drop_provider_state
                && (body.contains("invalid_encrypted_content")
                    || lower.contains("encrypted content could not be decrypted"))
            {
                attempt.drop_provider_state = true;
                return Parse::RetrySameSlot(
                    "400: retrying without prior encrypted reasoning items".into(),
                );
            }
            if !attempt.drop_provider_state
                && !attempt.drop_reasoning_items
                && lower.contains("without its required following item")
            {
                attempt.drop_reasoning_items = true;
                if let Some((_, rest)) = body.split_once("Item '")
                    && let Some((id, _)) = rest.split_once('\'')
                    && id.starts_with("rs_")
                    && id.len() <= 256
                {
                    *self.dangling_id.lock().unwrap() = Some(id.to_owned());
                }
                return Parse::RetrySameSlot(
                    "400: retrying without dangling prior reasoning items".into(),
                );
            }
        }
        // temperature or reasoning 400 -> drop the named field, same slot
        if let Some(p) = detect_400_fallback(
            status,
            body,
            attempt,
            &["reasoning"],
            self.route.reasoning.effort(),
        ) {
            return p;
        }
        let parsed = match parse_json_response(status, body) {
            Ok(p) => p,
            Err(err) => return Parse::Err(err),
        };
        let usage = Usage {
            prompt_tokens: parsed["usage"]["input_tokens"].as_u64().unwrap_or(0),
            completion_tokens: parsed["usage"]["output_tokens"].as_u64().unwrap_or(0),
            cached_prompt_tokens: parsed["usage"]["input_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0),
            cache_write_tokens: 0,
            reasoning_tokens: parsed["usage"]["output_tokens_details"]["reasoning_tokens"]
                .as_u64()
                .unwrap_or(0),
        };
        let mut text_parts: Vec<String> = vec![];
        let mut calls = vec![];
        let mut provider_state: Vec<Value> = vec![];
        if let Some(arr) = parsed["output"].as_array() {
            for item in arr {
                match item["type"].as_str() {
                    Some("message") => {
                        if let Some(content) = item["content"].as_array() {
                            for c in content {
                                if c["type"].as_str() == Some("output_text")
                                    && let Some(t) = c["text"].as_str()
                                {
                                    text_parts.push(t.to_string());
                                }
                            }
                        }
                    }
                    Some("reasoning") => {
                        provider_state.push(item.clone());
                    }
                    Some("function_call") => {
                        let id = item["call_id"].as_str().unwrap_or("").trim().to_string();
                        let name = item["name"].as_str().unwrap_or("").trim().to_string();
                        if id.is_empty() || name.is_empty() {
                            return Parse::UnusableReply(
                                ProviderError::Other(
                                    "malformed function_call in response: missing call_id or name"
                                        .into(),
                                ),
                                usage,
                            );
                        }
                        let raw = item["arguments"].as_str().unwrap_or("{}");
                        calls.push(ToolCall {
                            id,
                            name,
                            arguments: serde_json::from_str(raw)
                                .unwrap_or_else(|_| json!({"_raw": raw})),
                        });
                    }
                    _ => {}
                }
            }
        }
        let has_text = text_parts.iter().any(|t| !t.trim().is_empty());
        if parsed["status"].as_str() == Some("incomplete")
            && parsed["incomplete_details"]["reason"].as_str() == Some("max_output_tokens")
            && calls.is_empty()
            && !has_text
        {
            return Parse::UnusableReply(
                ProviderError::Other(
                    "output truncated at max_output_tokens with empty output; raise max_output_tokens or lower reasoning effort"
                        .into(),
                ),
                usage,
            );
        }
        if calls.is_empty() && !has_text {
            return Parse::ErrWithUsage(
                ProviderError::Other(format!(
                    "no usable output items in response: {}",
                    crate::text::excerpt_bytes(&parsed.to_string(), 500)
                )),
                usage,
            );
        }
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
                provider_state: if provider_state.is_empty() {
                    None
                } else {
                    Some(Value::Array(provider_state))
                },
            },
            usage,
        )
    }
}
