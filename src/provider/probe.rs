//! Dashboard connectivity probes reuse the review adapters and HTTP transport.
use super::http::{
    AttemptState, BodyReadError, HttpClient, HttpRequestSpec, HttpTransport, MAX_RESPONSE_BYTES,
    Parse, ProtocolAdapter, build_client, join_endpoint_url, read_bounded_body, shared_http_client,
};
use super::{ChatMessage, LedgerHandle, ModelClient, ProviderError, Usage};
use crate::config::{ModelRoute, Protocol, VeraEndpoint};
use serde_json::{Value, json};
use std::time::Duration;

fn transport(
    role: &str,
    requests: u32,
    retries: u32,
    timeout_secs: u64,
) -> Result<HttpTransport, ProviderError> {
    HttpTransport::new(LedgerHandle::new(), requests, retries, role, timeout_secs)
}

pub async fn model(mut route: ModelRoute, key: String) -> Result<(), ProviderError> {
    if route.protocol == Protocol::Scripted {
        return Err(ProviderError::Other(
            "connectivity tests require an HTTP protocol".into(),
        ));
    }
    route.cache = false;
    let transport = transport("connectivity", 3, 1, route.timeout_secs)?;
    let client = build_client(route, Some(key), None, transport)?;
    client
        .complete(&[ChatMessage::user("Reply with OK.")], &[])
        .await?;
    Ok(())
}

struct Embedding {
    endpoint: VeraEndpoint,
    key: String,
}
impl ProtocolAdapter for Embedding {
    fn label(&self) -> String {
        "embedding-connectivity".into()
    }
    fn model(&self) -> &str {
        &self.endpoint.model
    }
    fn requested_reasoning(&self) -> String {
        "none".into()
    }
    fn effective_reasoning(&self, _: &AttemptState) -> String {
        "none".into()
    }
    fn build(
        &self,
        _: &[ChatMessage],
        _: &[super::ToolSpec],
        _: &mut AttemptState,
    ) -> Result<HttpRequestSpec, ProviderError> {
        Ok(HttpRequestSpec {
            url: join_endpoint_url(&self.endpoint.base_url, None, "/embeddings"),
            headers: vec![("Authorization".into(), format!("Bearer {}", self.key))],
            body: json!({"model": self.endpoint.model, "input": ["connectivity test"]}),
        })
    }
    fn parse(&self, status: u16, body: &str, _: &mut AttemptState) -> Parse {
        let value = serde_json::from_str::<Value>(body).ok();
        if (200..300).contains(&status)
            && value
                .as_ref()
                .and_then(|v| v["data"][0]["embedding"].as_array())
                .is_some_and(|v| !v.is_empty())
        {
            Parse::Ok(ChatMessage::user("ok"), Usage::default())
        } else {
            Parse::Err(ProviderError::Http(format!(
                "embedding probe: HTTP {status}"
            )))
        }
    }
}

pub async fn embedding(endpoint: VeraEndpoint, key: String) -> Result<(), ProviderError> {
    let key = key.trim().to_string();
    crate::redact::register(&key);
    let timeout_secs = u64::from(
        endpoint
            .timeout_secs
            .unwrap_or(crate::config::DEFAULT_EMBED_TIMEOUT_SECS),
    );
    let client = HttpClient {
        adapter: Embedding { endpoint, key },
        transport: transport("embedding-connectivity", 3, 1, timeout_secs)?,
    };
    client.complete(&[], &[]).await?;
    Ok(())
}

pub async fn models(route: &ModelRoute, key: &str) -> Result<Vec<String>, ProviderError> {
    let key = key.trim();
    let _secret_guard = crate::redact::ScopedSecret::new(key);
    let http = shared_http_client()?;
    let base = route
        .base_url
        .as_deref()
        .unwrap_or(match route.protocol {
            Protocol::Anthropic => "https://api.anthropic.com",
            Protocol::Gemini => "https://generativelanguage.googleapis.com",
            _ => "",
        })
        .trim_end_matches('/');
    let (url, auth) = match route.protocol {
        Protocol::OpenaiChat | Protocol::OpenaiResponses => (
            join_endpoint_url(base, None, "/models"),
            ("Authorization", format!("Bearer {key}")),
        ),
        Protocol::Anthropic => (
            join_endpoint_url(base, Some("/v1"), "/v1/models"),
            ("x-api-key", key.into()),
        ),
        Protocol::Gemini => (
            join_endpoint_url(base, Some("/v1beta"), "/v1beta/models"),
            ("x-goog-api-key", key.into()),
        ),
        Protocol::Scripted => return Ok(vec![]),
    };
    let mut request = http
        .get(url)
        .timeout(Duration::from_secs(route.timeout_secs))
        .header(auth.0, auth.1);
    if route.protocol == Protocol::Anthropic {
        request = request.header("anthropic-version", "2023-06-01");
    }
    for (name, value) in super::http::route_headers(route) {
        request = request.header(name, value);
    }
    let response = request.send().await.map_err(|e| {
        ProviderError::Http(crate::redact::diagnostic(&e.without_url().to_string()))
    })?;
    if !response.status().is_success() {
        return Err(ProviderError::Http(format!(
            "model list: HTTP {}",
            response.status()
        )));
    }
    let body = read_bounded_body(response, MAX_RESPONSE_BYTES, false)
        .await
        .map_err(|e| match e {
            BodyReadError::Reqwest(err) => {
                ProviderError::Http(crate::redact::diagnostic(&err.without_url().to_string()))
            }
            BodyReadError::TooLarge(limit) => {
                ProviderError::Http(format!("model list exceeded {limit} byte limit"))
            }
        })?;
    let value: Value = serde_json::from_str(&body)
        .map_err(|e| ProviderError::Http(crate::redact::diagnostic(&e.to_string())))?;
    let items = value["data"]
        .as_array()
        .or_else(|| value["models"].as_array());
    let strip_gemini_prefix = route.protocol == Protocol::Gemini;
    Ok(items
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let raw = item["id"].as_str().or_else(|| item["name"].as_str())?;
            let normalized = if strip_gemini_prefix {
                raw.strip_prefix("models/").unwrap_or(raw)
            } else {
                raw
            };
            Some(normalized.to_owned())
        })
        .collect())
}
