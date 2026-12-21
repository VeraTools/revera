pub mod anchor;
pub mod baseline;
pub mod common;
pub mod dedup;
pub mod delegated;
pub mod panel;
pub mod validate;

use crate::config::{Config, Strategy};
use crate::report::RunReport;
use crate::state::ReviewState;
use common::ReviewRequest;

/// Dispatch on the configured (or --strategy-overridden) strategy.
pub async fn run(cfg: &Config, req: &ReviewRequest) -> anyhow::Result<(RunReport, ReviewState)> {
    let strategy = cfg.effective_strategy(req.strategy_override);
    match strategy {
        Strategy::Baseline => baseline::run(cfg, req).await,
        Strategy::Delegated => delegated::run(cfg, req).await,
        Strategy::Panel => panel::run(cfg, req).await,
    }
}

use crate::config::{ModelRoute, Protocol};
use crate::provider::anthropic::AnthropicClient;
use crate::provider::gemini::GeminiClient;
use crate::provider::openai_chat::OpenAiChatClient;
use crate::provider::openai_responses::OpenAiResponsesClient;
use crate::provider::scripted::ScriptedClient;
use crate::provider::{LedgerHandle, ModelClient, ProviderError};
use std::sync::Arc;

pub fn make_client(
    route: &ModelRoute,
    role: &str,
    cache_key: Option<String>,
    ledger: LedgerHandle,
    max_requests: u32,
    retries: u32,
    terminal_tool: &str,
) -> Result<Arc<dyn ModelClient>, ProviderError> {
    if route.fallback.is_empty() {
        return make_single_client(
            route,
            role,
            cache_key,
            ledger,
            max_requests,
            retries,
            terminal_tool,
        );
    }
    let mut clients = Vec::new();
    for alternative in route.routes() {
        let client = match make_single_client(
            alternative,
            role,
            cache_key.clone(),
            ledger.clone(),
            max_requests,
            retries,
            terminal_tool,
        ) {
            Ok(client) => Some(client),
            Err(ProviderError::MissingKey(_)) => None,
            Err(error) => return Err(error),
        };
        clients.push((alternative.model.clone(), client));
    }
    Ok(Arc::new(crate::provider::fallback::FallbackClient::new(
        clients,
        role,
        ledger,
        max_requests,
    )))
}

fn make_single_client(
    route: &ModelRoute,
    role: &str,
    cache_key: Option<String>,
    ledger: LedgerHandle,
    max_requests: u32,
    retries: u32,
    terminal_tool: &str,
) -> Result<Arc<dyn ModelClient>, ProviderError> {
    match route.protocol {
        Protocol::OpenaiChat => Ok(Arc::new(OpenAiChatClient::new_with_cache_key(
            route.clone(),
            ledger,
            max_requests,
            retries,
            role,
            cache_key,
        )?)),
        Protocol::OpenaiResponses => Ok(Arc::new(
            OpenAiResponsesClient::new_responses_with_cache_key(
                route.clone(),
                ledger,
                max_requests,
                retries,
                role,
                cache_key,
            )?,
        )),
        Protocol::Anthropic => Ok(Arc::new(AnthropicClient::new_anthropic(
            route.clone(),
            ledger,
            max_requests,
            retries,
            role,
        )?)),
        Protocol::Gemini => Ok(Arc::new(GeminiClient::new_gemini(
            route.clone(),
            ledger,
            max_requests,
            retries,
            role,
        )?)),
        Protocol::Scripted => {
            let p = route.script.clone().ok_or_else(|| {
                ProviderError::Other(format!("role {role}: scripted route needs script path"))
            })?;
            Ok(Arc::new(ScriptedClient::new(
                &p,
                role,
                ledger,
                terminal_tool,
            )?))
        }
    }
}

/// Deterministic, credential-free cache identity for one review strategy and lane.
pub fn cache_key(cfg: &Config, strategy: &str, role: &str, file: Option<&str>) -> String {
    let fingerprint = serde_json::to_string(&cfg.review_fingerprint(strategy))
        .expect("serializing a JSON value cannot fail");
    cache_key_from_fingerprint(&fingerprint, role, file)
}

/// Same as [`cache_key`], reusing a pre-serialized `review_fingerprint` string.
pub(crate) fn cache_key_from_fingerprint(
    fingerprint: &str,
    role: &str,
    file: Option<&str>,
) -> String {
    use sha2::{Digest, Sha256};

    let material = format!("{fingerprint}\0{role}\0{}", file.unwrap_or(""));
    let digest = hex::encode(Sha256::digest(material.as_bytes()));
    format!("revera-{}", &digest[..16])
}

#[cfg(test)]
mod tests {
    use super::cache_key;
    use crate::config::Config;

    #[test]
    fn cache_key_is_stable_lane_specific_and_credential_free() {
        let cfg = Config::parse(
            r#"
models:
  investigator:
    protocol: openai-chat
    base_url: https://api.example.com/v1
    api_key_env: CACHE_KEY_SECRET_ENV_NAME
    model: test-model
    extra_headers:
      x-test-secret: CACHE_KEY_SECRET_VALUE
vera: {enabled: false}
"#,
            "cache-key-test",
        )
        .unwrap();
        assert!(cfg.models.investigator.cache);
        let fingerprint = cfg.review_fingerprint("baseline");
        let mut cache_disabled = cfg.clone();
        cache_disabled.models.investigator.cache = false;
        assert_eq!(fingerprint, cache_disabled.review_fingerprint("baseline"));
        let first = cache_key(&cfg, "baseline", "investigator", None);
        assert!(first.starts_with("revera-"));
        assert_eq!(first.len(), "revera-".len() + 16);
        assert_eq!(first, cache_key(&cfg, "baseline", "investigator", None));
        assert_ne!(first, cache_key(&cfg, "baseline", "validator", None));
        assert_ne!(
            first,
            cache_key(&cfg, "baseline", "investigator", Some("src/a.rs"))
        );
        assert!(!first.contains("CACHE_KEY_SECRET_ENV_NAME"));
        assert!(!first.contains("CACHE_KEY_SECRET_VALUE"));
    }
}
