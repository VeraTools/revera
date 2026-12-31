use crate::findings::Severity;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    #[default]
    Baseline,
    Delegated,
    Panel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Default)]
pub enum PublishMode {
    #[default]
    DryRun,
    Comment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    OpenaiChat,
    OpenaiResponses,
    Anthropic,
    Gemini,
    Scripted,
}

impl Protocol {
    /// Whether this protocol goes over the HTTP transport + adapter stack.
    pub fn is_http(&self) -> bool {
        !matches!(self, Protocol::Scripted)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewConfig {
    #[serde(default)]
    pub strategy: Strategy,
    #[serde(default = "default_max_findings")]
    pub max_findings: usize,
    #[serde(default)]
    pub publish: PublishMode,
    #[serde(default)]
    pub publish_uncertain: bool,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_tool_output")]
    pub max_tool_output_bytes: usize,
    #[serde(default = "default_diff_bytes")]
    pub max_diff_bytes: usize,
    #[serde(default)]
    pub min_severity: Severity,
    /// Accepted findings below this severity are listed in the summary
    /// instead of posted inline (they are still validated and reported).
    #[serde(default = "default_inline_min_severity")]
    pub inline_min_severity: Severity,
    /// Evaluation-only knob: `false` skips the validation pass. Candidates
    /// are then reported as unvalidated, are never publishable, and never
    /// seed stored state; `publish: comment` is rejected. Default true.
    #[serde(default = "default_true")]
    pub validate: bool,
    /// Repository guidance read from the immutable base commit.
    #[serde(default)]
    pub guidance: GuidanceMode,
    #[serde(default = "default_guidance_bytes")]
    pub guidance_max_bytes: usize,
    #[serde(default)]
    pub notes: String,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize, Default, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum GuidanceMode {
    #[default]
    Off,
    Review,
    Agents,
    Skills,
}

impl GuidanceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Review => "review",
            Self::Agents => "agents",
            Self::Skills => "skills",
        }
    }
}

fn default_guidance_bytes() -> usize {
    16 * 1024
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetConfig {
    #[serde(default = "default_tool_calls")]
    pub agent_max_tool_calls: u32,
    /// Tool calls per validator; never more than `agent_max_tool_calls`.
    #[serde(default = "default_validator_tool_calls")]
    pub validator_max_tool_calls: u32,
    #[serde(default = "default_agent_seconds")]
    pub agent_max_seconds: u64,
    #[serde(default = "default_run_requests")]
    pub run_max_requests: u32,
    #[serde(default = "default_run_seconds")]
    pub run_max_seconds: u64,
    #[serde(default = "default_retries")]
    pub retries: u32,
}

impl BudgetConfig {
    /// Tool calls one validator may make.
    pub fn validator_tool_calls(&self) -> u32 {
        self.validator_max_tool_calls.min(self.agent_max_tool_calls)
    }
}

/// Reasoning effort levels; `none` disables and emits no reasoning fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

impl ReasoningEffort {
    /// Effort -> thinking budget in tokens (where the provider takes a budget).
    pub fn budget(&self) -> u64 {
        match self {
            Self::None => 0,
            Self::Minimal => 1024,
            Self::Low => 2048,
            Self::Medium => 8192,
            Self::High => 16384,
            Self::Xhigh => 32768,
            Self::Max => 65536,
        }
    }
    /// Wire spelling (openai has no "xhigh" on non-gpt-5 models — caller maps).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Which wire field openai-chat uses for reasoning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningField {
    #[default]
    Auto,
    Openai,
    Openrouter,
}

/// Long form of `reasoning:`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReasoningSpec {
    #[serde(default)]
    pub effort: ReasoningEffort,
    #[serde(default)]
    pub budget_tokens: Option<u64>,
    #[serde(default)]
    pub field: ReasoningField,
}

/// `reasoning: medium` or the long `{effort, budget_tokens, field}` form.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Reasoning {
    Effort(ReasoningEffort),
    Spec(ReasoningSpec),
}

impl Default for Reasoning {
    fn default() -> Self {
        Reasoning::Effort(ReasoningEffort::Medium)
    }
}

impl Reasoning {
    pub fn effort(&self) -> ReasoningEffort {
        match self {
            Reasoning::Effort(e) => *e,
            Reasoning::Spec(s) => s.effort,
        }
    }
    pub fn budget_tokens(&self) -> Option<u64> {
        match self {
            Reasoning::Effort(_) => None,
            Reasoning::Spec(s) => s.budget_tokens,
        }
    }
    pub fn field(&self) -> ReasoningField {
        match self {
            Reasoning::Effort(_) => ReasoningField::Auto,
            Reasoning::Spec(s) => s.field,
        }
    }
    /// Effective thinking budget: explicit budget wins, else effort->budget.
    pub fn effective_budget(&self) -> u64 {
        self.budget_tokens()
            .unwrap_or_else(|| self.effort().budget())
    }
    pub fn enabled(&self) -> bool {
        self.effort() != ReasoningEffort::None
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRoute {
    pub protocol: Protocol,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub model: String,
    #[serde(default = "default_max_output")]
    pub max_output_tokens: u32,
    /// Per-request HTTP timeout; agent and run deadlines still apply.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Send explicit provider prompt-cache hints where supported.
    #[serde(default = "default_true")]
    pub cache: bool,
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    #[serde(default)]
    pub extra_headers: HashMap<String, String>,
    /// Header name sent on every request with a stable per-run session id.
    /// Defaults to `x-opencode-session` when the base_url host is opencode.ai.
    #[serde(default)]
    pub session_header: Option<String>,
    pub script: Option<PathBuf>,
    /// Reasoning/thinking level; on by default (medium). `none` disables.
    #[serde(default)]
    pub reasoning: Reasoning,
    /// Ordered alternatives; fallback entries cannot themselves have fallbacks.
    #[serde(default, deserialize_with = "deserialize_fallbacks")]
    pub fallback: Vec<ModelRoute>,
}

fn deserialize_fallbacks<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<ModelRoute>, D::Error> {
    use serde::de::Error;
    let routes = Vec::<serde_json::Value>::deserialize(deserializer)?;
    routes
        .into_iter()
        .map(|route| {
            if route.get("fallback").is_some() {
                return Err(D::Error::custom("fallback routes cannot contain fallback"));
            }
            serde_json::from_value(route).map_err(D::Error::custom)
        })
        .collect()
}

impl ModelRoute {
    pub fn routes(&self) -> impl Iterator<Item = &ModelRoute> {
        std::iter::once(self).chain(self.fallback.iter())
    }

    pub fn credentials_available(&self, is_set: &dyn Fn(&str) -> bool) -> bool {
        !self.protocol.is_http() || self.api_key_env.as_deref().is_some_and(is_set)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoutRoute {
    pub name: String,
    #[serde(flatten)]
    pub route: ModelRoute,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelsConfig {
    pub investigator: ModelRoute,
    /// Omitted validator inherits the investigator route (fresh context).
    pub validator: Option<ModelRoute>,
    pub fixer: Option<ModelRoute>,
    pub fix_verifier: Option<ModelRoute>,
    pub lead: Option<ModelRoute>,
    pub workers: Option<Vec<ModelRoute>>,
    pub scouts: Option<Vec<ScoutRoute>>,
}

impl ModelsConfig {
    fn finalize(&mut self) {
        if self.workers.as_ref().is_some_and(|ws| ws.is_empty()) {
            self.workers = None;
        }
        if self.scouts.as_ref().is_some_and(|ss| ss.is_empty()) {
            self.scouts = None;
        }
        let named = [
            &mut self.fixer,
            &mut self.fix_verifier,
            &mut self.validator,
            &mut self.lead,
        ];
        for route in std::iter::once(&mut self.investigator)
            .chain(named.into_iter().flatten())
            .chain(self.workers.iter_mut().flatten())
            .chain(self.scouts.iter_mut().flatten().map(|s| &mut s.route))
        {
            finalize_route(route);
        }
    }

    fn named_routes(&self) -> Vec<(String, &ModelRoute)> {
        let mut routes: Vec<(String, &ModelRoute)> =
            vec![("investigator".into(), &self.investigator)];
        for (name, r) in [
            ("validator", &self.validator),
            ("fixer", &self.fixer),
            ("fix_verifier", &self.fix_verifier),
            ("lead", &self.lead),
        ] {
            if let Some(r) = r {
                routes.push((name.into(), r));
            }
        }
        for (i, w) in self.workers.iter().flatten().enumerate() {
            routes.push((format!("workers[{i}]"), w));
        }
        for s in self.scouts.iter().flatten() {
            routes.push((format!("scouts.{}", s.name), &s.route));
        }
        routes
    }
}

/// Names the `models` block where a preset name is expected.
pub const PRIMARY_MODELS: &str = "primary";

/// Preset names double as PR comment commands, so they are lowercase words
/// that cannot shadow an existing command.
fn check_preset_name(name: &str) -> Result<()> {
    let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    if name.is_empty()
        || name.len() > 32
        || !name.starts_with(word)
        || !name.ends_with(word)
        || !name.chars().all(|c| word(c) || c == '-')
    {
        bail!(
            "model_presets.{name}: use 1 to 32 lowercase letters, digits and hyphens, starting and ending with a letter or digit"
        );
    }
    if matches!(
        name,
        PRIMARY_MODELS
            | "review"
            | "quick"
            | "standard"
            | "deep"
            | "fix"
            | "help"
            | "all"
            | "status"
            | "cancel"
    ) {
        bail!("model_presets.{name}: this name is reserved for a Revera command");
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Default)]
pub enum VeraBackend {
    Api,
    #[default]
    Local,
    BlinkCode,
}

impl VeraBackend {
    pub fn name(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Local => "local",
            Self::BlinkCode => "blink-code",
        }
    }

    pub fn vera_backend(self) -> &'static str {
        match self {
            Self::Local => LOCAL_VERA_BACKEND,
            _ => self.name(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VeraEndpoint {
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    /// Reranker only: `generic` (Jina/Cohere/SiliconFlow-style `/rerank`) or
    /// `voyage`. Unset lets Vera infer it from the base URL.
    #[serde(default)]
    pub protocol: Option<RerankerProtocol>,
    /// Reranker only: path joined onto `base_url` (Vera default `/rerank`).
    #[serde(default)]
    pub endpoint_path: Option<String>,
    /// Reranker only: `true`/`false` send `return_documents` explicitly;
    /// `omit` leaves the field out for providers that reject it. Unset keeps
    /// Vera's default (`false`).
    #[serde(default)]
    pub return_documents: Option<ReturnDocuments>,
    /// Reranker only: candidates to rerank (Revera default
    /// [`DEFAULT_RERANK_CANDIDATES`]).
    #[serde(default)]
    pub candidates: Option<u32>,
    /// Reranker only: characters per document; 0 is unlimited (Revera default
    /// [`DEFAULT_RERANK_MAX_DOC_CHARS`]).
    #[serde(default)]
    pub max_doc_chars: Option<u32>,
    /// Embedding only: concurrent embedding requests (Revera default
    /// [`DEFAULT_EMBED_MAX_CONCURRENT`]).
    #[serde(default)]
    pub max_concurrent_requests: Option<u32>,
    /// Embedding only: inputs in flight across requests (Revera default
    /// [`DEFAULT_EMBED_MAX_IN_FLIGHT`]).
    #[serde(default)]
    pub max_in_flight_inputs: Option<u32>,
    /// Embedding only: per-request timeout in seconds (Revera default
    /// [`DEFAULT_EMBED_TIMEOUT_SECS`]).
    #[serde(default)]
    pub timeout_secs: Option<u32>,
}

// Mirror Vera's defaults for embedding throughput (two 128-input requests at
// a time, 120 s timeout) and reranker budgets.
// Revera sets them explicitly because `vera config set` cannot clear a
// numeric key, so the persistent Vera home would otherwise keep whatever an
// earlier run or Revera release stored; older Vera (8 / 16 / 60 s) timed out
// on hosted endpoints.
pub const DEFAULT_EMBED_MAX_CONCURRENT: u32 = 8;
pub const DEFAULT_EMBED_MAX_IN_FLIGHT: u32 = 256;
pub const DEFAULT_EMBED_TIMEOUT_SECS: u32 = 120;
pub const DEFAULT_RERANK_CANDIDATES: u32 = 20;
pub const DEFAULT_RERANK_MAX_DOC_CHARS: u32 = 2000;

impl VeraEndpoint {
    /// `vera config set` pairs tuning embedding throughput. Not part of the
    /// index identity: they change how fast the index is built, not what it
    /// contains.
    pub fn embedding_config_pairs(&self) -> Vec<(&'static str, String)> {
        vec![
            (
                "embedding.max_concurrent_requests",
                self.max_concurrent_requests
                    .unwrap_or(DEFAULT_EMBED_MAX_CONCURRENT)
                    .to_string(),
            ),
            (
                "embedding.max_in_flight_inputs",
                self.max_in_flight_inputs
                    .unwrap_or(DEFAULT_EMBED_MAX_IN_FLIGHT)
                    .to_string(),
            ),
            (
                "embedding.timeout_secs",
                self.timeout_secs
                    .unwrap_or(DEFAULT_EMBED_TIMEOUT_SECS)
                    .to_string(),
            ),
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum ReturnDocuments {
    Send(bool),
    Omit(OmitTag),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OmitTag {
    Omit,
}

impl ReturnDocuments {
    /// Value for `vera config set retrieval.reranker_return_documents`.
    pub fn config_value(this: Option<Self>) -> &'static str {
        match this {
            None | Some(Self::Send(false)) => "false",
            Some(Self::Send(true)) => "true",
            Some(Self::Omit(_)) => "null",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RerankerProtocol {
    Generic,
    Voyage,
}

impl RerankerProtocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Generic => "generic",
            Self::Voyage => "voyage",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VeraConfig {
    #[serde(default = "default_vera_exe")]
    pub executable: String,
    pub version: Option<String>,
    /// When false: skip indexing and remove the vera_* tools entirely.
    /// A present `vera:` section opts in (default true); an absent one means
    /// disabled (see `impl Default for VeraConfig`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub backend: VeraBackend,
    pub embedding: Option<VeraEndpoint>,
    pub reranker: Option<VeraEndpoint>,
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Revera-owned Vera home (config + local models). Defaults to
    /// `$REVERA_VERA_HOME`, else `$XDG_CACHE_HOME/revera/vera-home`, else
    /// `~/.cache/revera/vera-home`. Never the user's global Vera home.
    #[serde(default)]
    pub home: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubConfig {
    #[serde(default = "default_token_env")]
    pub token_env: String,
    #[serde(default = "default_marker")]
    pub summary_marker: String,
    /// Login the token posts as when `/user` cannot name it (installation
    /// tokens). Only comments by this author are treated as Revera's own.
    #[serde(default = "default_bot_login")]
    pub bot_login: String,
    /// Allow publishing comments on forked-PR events (default false).
    #[serde(default)]
    pub allow_forks: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegatedConfig {
    #[serde(default = "default_max_questions")]
    pub max_questions: usize,
    #[serde(default = "default_worker_tool_calls")]
    pub worker_max_tool_calls: u32,
    #[serde(default = "default_worker_seconds")]
    pub worker_max_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct PanelConfig {
    pub focuses: Vec<String>,
    pub scout_max_tool_calls: u32,
    pub focuses_explicit: bool,
    pub scout_max_tool_calls_explicit: bool,
}

impl<'de> Deserialize<'de> for PanelConfig {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            focuses: Option<Vec<String>>,
            scout_max_tool_calls: Option<u32>,
        }
        let raw = Raw::deserialize(d)?;
        Ok(Self {
            focuses_explicit: raw.focuses.is_some(),
            focuses: raw.focuses.unwrap_or_else(default_focuses),
            scout_max_tool_calls_explicit: raw.scout_max_tool_calls.is_some(),
            scout_max_tool_calls: raw
                .scout_max_tool_calls
                .unwrap_or_else(default_scout_tool_calls),
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileOverride {
    pub review: Option<ReviewOverride>,
    pub budget: Option<BudgetOverride>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewOverride {
    pub strategy: Option<Strategy>,
    pub max_findings: Option<usize>,
    pub publish: Option<PublishMode>,
    pub publish_uncertain: Option<bool>,
    pub concurrency: Option<usize>,
    pub max_tool_output_bytes: Option<usize>,
    pub max_diff_bytes: Option<usize>,
    pub min_severity: Option<Severity>,
    pub inline_min_severity: Option<Severity>,
    pub guidance: Option<GuidanceMode>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetOverride {
    pub agent_max_tool_calls: Option<u32>,
    pub validator_max_tool_calls: Option<u32>,
    pub agent_max_seconds: Option<u64>,
    pub run_max_requests: Option<u32>,
    pub run_max_seconds: Option<u64>,
    pub retries: Option<u32>,
}

/// Opt-in public technical evidence. Credentials are optional (hosted Exa is free).
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebSearchConfig {
    pub enabled: bool,
    #[serde(skip_serializing)]
    pub api_key_env: String,
    pub free_first: bool,
    pub allow_private: bool,
    pub max_searches_per_review: u32,
    pub max_reads_per_review: u32,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            api_key_env: "EXA_API_KEY".into(),
            free_first: false,
            allow_private: false,
            max_searches_per_review: 4,
            max_reads_per_review: 4,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Trusted operator playbook, loaded separately from repository YAML.
    #[serde(skip)]
    pub playbook: crate::playbook::Playbook,
    #[serde(skip)]
    builtin_deep: bool,
    /// Custom header values sourced from `${VAR}` interpolation during config parse.
    #[serde(skip)]
    interpolated_extra_header_values: Vec<String>,
    #[serde(default)]
    pub review: ReviewConfig,
    #[serde(default)]
    pub budget: BudgetConfig,
    pub models: ModelsConfig,
    /// Named alternatives to `models`; selecting one replaces the whole block.
    #[serde(default)]
    pub model_presets: std::collections::BTreeMap<String, ModelsConfig>,
    #[serde(default)]
    pub vera: VeraConfig,
    #[serde(default)]
    pub web_search: WebSearchConfig,
    #[serde(default)]
    pub github: GithubConfig,
    #[serde(default)]
    pub delegated: DelegatedConfig,
    #[serde(default)]
    pub panel: PanelConfig,
    #[serde(default)]
    pub profiles: HashMap<String, ProfileOverride>,
}

fn default_true() -> bool {
    true
}
fn default_inline_min_severity() -> Severity {
    Severity::Medium
}

fn default_max_findings() -> usize {
    10
}
fn default_concurrency() -> usize {
    4
}
fn default_tool_output() -> usize {
    12000
}
fn default_diff_bytes() -> usize {
    200_000
}
fn default_tool_calls() -> u32 {
    50
}
fn default_agent_seconds() -> u64 {
    900
}
fn default_run_requests() -> u32 {
    300
}
fn default_run_seconds() -> u64 {
    1800
}
fn default_validator_tool_calls() -> u32 {
    12
}

fn default_retries() -> u32 {
    3
}
fn default_max_output() -> u32 {
    16000
}
fn default_timeout_secs() -> u64 {
    300
}
fn default_temperature() -> f64 {
    0.2
}
fn default_vera_exe() -> String {
    "vera".into()
}
fn default_token_env() -> String {
    "GITHUB_TOKEN".into()
}
fn default_marker() -> String {
    "<!-- revera-summary -->".into()
}
fn default_bot_login() -> String {
    "github-actions[bot]".into()
}
fn default_max_questions() -> usize {
    4
}
fn default_worker_tool_calls() -> u32 {
    24
}
fn default_worker_seconds() -> u64 {
    360
}
fn default_focuses() -> Vec<String> {
    vec!["general".into(), "cross-file".into()]
}
fn default_scout_tool_calls() -> u32 {
    30
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            strategy: Strategy::default(),
            max_findings: default_max_findings(),
            publish: PublishMode::default(),
            publish_uncertain: false,
            concurrency: default_concurrency(),
            max_tool_output_bytes: default_tool_output(),
            max_diff_bytes: default_diff_bytes(),
            min_severity: Severity::default(),
            inline_min_severity: default_inline_min_severity(),
            validate: default_true(),
            guidance: GuidanceMode::default(),
            guidance_max_bytes: default_guidance_bytes(),
            notes: String::new(),
        }
    }
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            agent_max_tool_calls: default_tool_calls(),
            validator_max_tool_calls: default_validator_tool_calls(),
            agent_max_seconds: default_agent_seconds(),
            run_max_requests: default_run_requests(),
            run_max_seconds: default_run_seconds(),
            retries: default_retries(),
        }
    }
}

impl Default for DelegatedConfig {
    fn default() -> Self {
        Self {
            max_questions: default_max_questions(),
            worker_max_tool_calls: default_worker_tool_calls(),
            worker_max_seconds: default_worker_seconds(),
        }
    }
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            focuses: default_focuses(),
            scout_max_tool_calls: default_scout_tool_calls(),
            focuses_explicit: false,
            scout_max_tool_calls_explicit: false,
        }
    }
}

impl Default for VeraConfig {
    fn default() -> Self {
        Self {
            executable: default_vera_exe(),
            version: None,
            enabled: false,
            backend: VeraBackend::default(),
            embedding: None,
            reranker: None,
            exclude: vec![],
            home: None,
        }
    }
}

/// Repository paths no model-facing surface (file tools, grep, Vera index,
/// guidance) may read: likely credential material, even when tracked.
pub const SENSITIVE_GLOBS: &[&str] = &[
    ".env",
    ".env.*",
    "**/.env",
    "**/.env.*",
    "*.pem",
    "**/*.pem",
    "*.key",
    "**/*.key",
    "*.p12",
    "**/*.p12",
    "*.pfx",
    "**/*.pfx",
    "**/id_rsa*",
    "**/id_ed25519*",
    "**/id_ecdsa*",
    ".npmrc",
    "**/.npmrc",
    ".pypirc",
    "**/.pypirc",
    ".netrc",
    "**/.netrc",
    ".revera/**",
    ".vera/**",
    ".vera.build/**",
    ".vera.old/**",
    ".vera.resume/**",
];

/// Schema of the Revera-side index identity; bump when its meaning changes.
const INDEX_IDENTITY_SCHEMA: u32 = 2;

impl VeraConfig {
    /// Stable identity of everything that shapes the on-disk index: Vera
    /// version, embedding backend/origin/model and the effective corpus
    /// exclusions. Query-time settings (reranker, review models, budgets,
    /// guidance) and credentials are deliberately absent so they never
    /// invalidate a warm index.
    pub fn index_identity(&self) -> serde_json::Value {
        let embedding = match self.backend {
            VeraBackend::Api => self.embedding.as_ref().map(
                |e| serde_json::json!({"base_url": identity_url(&e.base_url), "model": e.model}),
            ),
            VeraBackend::Local | VeraBackend::BlinkCode => {
                Some(serde_json::json!({"local": self.backend.vera_backend()}))
            }
        };
        serde_json::json!({
            "schema": INDEX_IDENTITY_SCHEMA,
            "version": self.version,
            "backend": self.backend.name(),
            "embedding": embedding,
            "exclude": self.effective_excludes(),
        })
    }

    /// Short stable hash of [`Self::index_identity`] (Action cache key).
    pub fn index_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let h = Sha256::digest(self.index_identity().to_string().as_bytes());
        hex::encode(&h[..12])
    }

    /// Configured exclusions plus [`SENSITIVE_GLOBS`], deduplicated in order.
    pub fn effective_excludes(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for g in self
            .exclude
            .iter()
            .map(String::as_str)
            .chain(SENSITIVE_GLOBS.iter().copied())
        {
            let g = g.trim();
            if !g.is_empty() && !out.iter().any(|x| x == g) {
                out.push(g.to_string());
            }
        }
        out
    }

    /// Query-time reranker identity: part of the review fingerprint, not
    /// the index identity.
    pub fn reranker_identity(&self) -> serde_json::Value {
        match &self.reranker {
            None => serde_json::Value::Null,
            Some(r) => serde_json::json!({
                "base_url": identity_url(&r.base_url),
                "model": r.model,
                "protocol": r.protocol.map(|p| p.as_str()),
                "endpoint_path": r.endpoint_path,
                "return_documents": crate::config::ReturnDocuments::config_value(r.return_documents),
                "candidates": r.candidates.unwrap_or(DEFAULT_RERANK_CANDIDATES),
                "max_doc_chars": r.max_doc_chars.unwrap_or(DEFAULT_RERANK_MAX_DOC_CHARS),
            }),
        }
    }
}

impl VeraConfig {
    /// Revera-owned Vera home; see [`VeraConfig::home`].
    pub fn vera_home(&self) -> PathBuf {
        if let Some(h) = &self.home {
            return h.clone();
        }
        if let Some(h) = std::env::var_os("REVERA_VERA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(h);
        }
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
            });
        cache.join("revera/vera-home")
    }
}

/// Vera backend used for `vera.backend: local` (CPU static embeddings that
/// need no GPU and no API key).
pub const LOCAL_VERA_BACKEND: &str = "potion-code";

/// URL identity that retains routing and query names but never userinfo or query values.
pub fn identity_url(input: &str) -> String {
    let Ok(mut url) = url::Url::parse(input) else {
        let base = input.split(['?', '#']).next().unwrap_or(input);
        return base.trim_end_matches('/').to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let mut names: Vec<String> = url
        .query_pairs()
        .map(|(name, _)| name.into_owned())
        .collect();
    names.sort();
    url.set_query(None);
    url.set_fragment(None);
    // trailing-slash variants keep one identity (and a warm Vera index)
    let base = url.as_str().trim_end_matches('/').to_string();
    if names.is_empty() {
        base
    } else {
        format!("{base}?names={}", serde_json::to_string(&names).unwrap())
    }
}

impl Default for GithubConfig {
    fn default() -> Self {
        Self {
            token_env: default_token_env(),
            summary_marker: default_marker(),
            bot_login: default_bot_login(),
            allow_forks: false,
        }
    }
}

/// A credential env var counts as set only when it has a non-blank value.
pub fn env_is_set(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.trim().is_empty())
}

/// Expand `${VAR}` occurrences; error names the unset var.
pub fn expand_env(s: &str) -> Result<String> {
    expand_env_with(s, &|name| std::env::var(name).ok())
}

pub fn expand_env_with(s: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String> {
    expand_env_checked(s, env, None)
}

fn expand_env_checked(
    s: &str,
    env: &dyn Fn(&str) -> Option<String>,
    github_env: Option<&str>,
) -> Result<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap());
    let mut error: Option<String> = None;
    let out = re
        .replace_all(s, |c: &regex::Captures| {
            let name = &c[1];
            if let Some(gh) = github_env
                && (name == gh || matches!(name, "GITHUB_TOKEN" | "ACTIONS_RUNTIME_TOKEN"))
            {
                if error.is_none() {
                    error = Some(format!(
                        "environment variable ${name} is reserved for GitHub and cannot be expanded in config"
                    ));
                }
                return String::new();
            }
            match env(name) {
                Some(v) if !v.is_empty() => v,
                Some(_) => {
                    if error.is_none() {
                        error = Some(format!(
                            "environment variable ${name} referenced by config is empty"
                        ));
                    }
                    String::new()
                }
                None => {
                    if error.is_none() {
                        error = Some(format!(
                            "environment variable ${name} referenced by config is not set"
                        ));
                    }
                    String::new()
                }
            }
        })
        .into_owned();
    if let Some(msg) = error {
        bail!("{msg}");
    }
    Ok(out)
}

/// `(expanded, written)` for each string that `${VAR}` expansion changed,
/// longest first.
fn expanded_strings(
    written: &serde_json::Value,
    expanded: &serde_json::Value,
    out: &mut Vec<(String, String)>,
) {
    use serde_json::Value;
    match (written, expanded) {
        (Value::String(w), Value::String(e)) if w != e => out.push((e.clone(), w.clone())),
        (Value::Array(w), Value::Array(e)) => {
            for (w, e) in w.iter().zip(e) {
                expanded_strings(w, e, out);
            }
        }
        (Value::Object(w), Value::Object(e)) => {
            for (k, w) in w {
                if let Some(e) = e.get(k) {
                    expanded_strings(w, e, out);
                }
            }
        }
        _ => {}
    }
    out.sort_by_key(|(e, _)| std::cmp::Reverse(e.len()));
}

/// Config errors quote the offending value. Quote `${VAR}` as written instead
/// of its expansion, which may be a credential nothing has registered yet.
fn hide_expanded(error: anyhow::Error, expanded: &[(String, String)]) -> anyhow::Error {
    let shown = format!("{error:#}");
    let mut safe = shown.clone();
    for (value, written) in expanded {
        safe = safe
            .replace(&format!("{value:?}"), &format!("{written:?}"))
            .replace(&format!("`{value}`"), &format!("`{written}`"));
        if value.len() >= 8 {
            safe = safe.replace(value.as_str(), written);
        }
    }
    if safe == shown {
        error
    } else {
        anyhow::Error::msg(safe)
    }
}

fn expand_json_strings(
    value: &mut serde_json::Value,
    env: &dyn Fn(&str) -> Option<String>,
    github_env: &str,
    in_extra_headers: bool,
    is_root: bool,
    interpolated_headers: &mut Vec<String>,
) -> Result<()> {
    match value {
        serde_json::Value::String(s) => {
            if s.contains("${") {
                *s = expand_env_checked(s, env, Some(github_env))?;
                if in_extra_headers {
                    interpolated_headers.push(s.clone());
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                expand_json_strings(item, env, github_env, false, false, interpolated_headers)?;
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_root
                    && k == "github"
                    && let serde_json::Value::Object(gh) = v
                {
                    for (gk, gv) in gh.iter_mut() {
                        // `github.token_env` is resolved up front before other fields.
                        if gk == "token_env" {
                            continue;
                        }
                        expand_json_strings(
                            gv,
                            env,
                            github_env,
                            false,
                            false,
                            interpolated_headers,
                        )?;
                    }
                    continue;
                }
                let child_extra_headers =
                    in_extra_headers || (k == "extra_headers" && v.is_object());
                expand_json_strings(
                    v,
                    env,
                    github_env,
                    child_extra_headers,
                    false,
                    interpolated_headers,
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) const ANTHROPIC_URL: &str = "https://api.anthropic.com";
pub(crate) const GEMINI_URL: &str = "https://generativelanguage.googleapis.com";

pub(crate) struct Destination<'a> {
    pub field: String,
    /// `None` for a scripted route.
    pub url: Option<&'a str>,
    pub key: &'a str,
    pub headers: Vec<(String, &'a str)>,
}

/// The `${VAR}` uses of a config text: every `base_url` that has one, and the
/// first other field that does. `extra_headers` are left to
/// [`Config::destinations`], since their expanded values are recorded.
pub(crate) fn interpolations(text: &str) -> Result<(Vec<String>, Option<String>)> {
    fn walk(
        value: &serde_json::Value,
        path: &str,
        urls: &mut Vec<String>,
        other: &mut Option<String>,
    ) {
        match value {
            serde_json::Value::String(s) if s.contains("${") => {
                if path.ends_with(".base_url") {
                    urls.push(s.clone());
                } else {
                    other.get_or_insert_with(|| path.to_owned());
                }
            }
            serde_json::Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    walk(item, &format!("{path}[{i}]"), urls, other);
                }
            }
            serde_json::Value::Object(map) => {
                for (key, item) in map {
                    if key != "extra_headers" {
                        let dot = if path.is_empty() { "" } else { "." };
                        walk(item, &format!("{path}{dot}{key}"), urls, other);
                    }
                }
            }
            _ => {}
        }
    }
    let raw: serde_json::Value = serde_saphyr::from_str(text).context("invalid config")?;
    let (mut urls, mut other) = (vec![], None);
    walk(&raw, "", &mut urls, &mut other);
    Ok((urls, other))
}

/// True when a custom HTTP header name typically carries credential material.
pub fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
    ) || lower.contains("cookie")
        || lower.contains("key")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("auth")
        || lower.contains("password")
        || lower.contains("credential")
}

fn finalize_route(r: &mut ModelRoute) {
    for fallback in &mut r.fallback {
        finalize_route(fallback);
    }
    if r.session_header.is_none() && r.base_url.as_deref().is_some_and(is_opencode_host) {
        r.session_header = Some("x-opencode-session".into());
    }
}

/// `[A-Za-z_][A-Za-z0-9_]*`
pub fn is_env_name(s: &str) -> bool {
    let mut c = s.chars();
    matches!(c.next(), Some(ch) if ch == '_' || ch.is_ascii_alphabetic())
        && c.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

/// Shared policy for model credentials and dashboard-managed environment names.
pub fn check_credential_env(what: &str, name: &str, github_env: &str) -> Result<()> {
    if !is_env_name(name) {
        // The value may be a pasted key, so don't echo it.
        bail!(
            "{what}: use the name of an environment variable (letters, digits and _, not starting with a digit), not the key itself"
        );
    }
    if name == github_env || matches!(name, "GITHUB_TOKEN" | "ACTIONS_RUNTIME_TOKEN") {
        bail!("{what}: {name} is reserved for GitHub and cannot be sent to a model provider");
    }
    Ok(())
}

/// Credential-bearing endpoints must be absolute https URLs without
/// embedded userinfo; plain http is allowed only for loopback hosts.
/// `strict` (event mode, where CI secrets are present): https only, plain
/// http only for loopback. Always: absolute URL without embedded credentials.
pub fn check_endpoint_url(what: &str, u: &str, strict: bool) -> Result<()> {
    let parsed =
        url::Url::parse(u).with_context(|| format!("{what}: {u:?} is not an absolute URL"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("{what}: credentials must not be embedded in the URL");
    }
    let loopback = matches!(
        parsed.host(),
        Some(url::Host::Domain("localhost"))
            | Some(url::Host::Ipv4(std::net::Ipv4Addr::LOCALHOST))
            | Some(url::Host::Ipv6(std::net::Ipv6Addr::LOCALHOST))
    );
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if loopback || !strict => Ok(()),
        s => bail!("{what}: scheme {s:?} is not allowed (use https; http only for localhost)"),
    }
}

/// Whether `base_url` points at opencode.ai or a subdomain. Anything that
/// does not parse as an absolute URL, or has no host, is false.
pub fn is_opencode_host(base_url: &str) -> bool {
    let Ok(u) = url::Url::parse(base_url) else {
        return false;
    };
    let Some(host) = u.host_str().map(str::to_lowercase) else {
        return false;
    };
    host == "opencode.ai" || host.ends_with(".opencode.ai")
}

/// Syntactic shape of a route: required fields present, header names valid.
/// Runs for every route at load time; credentials are checked separately by
/// `validate_for` so an unused route cannot block a run.
fn check_route_shape(name: &str, r: &ModelRoute) -> Result<()> {
    for (i, fallback) in r.fallback.iter().enumerate() {
        check_route_shape(&format!("{name}.fallback[{i}]"), fallback)?;
    }
    if !(10..=3600).contains(&r.timeout_secs) {
        bail!("{name}: timeout_secs must be between 10 and 3600 seconds");
    }
    match r.protocol {
        Protocol::OpenaiChat | Protocol::OpenaiResponses => {
            if r.base_url.as_deref().is_none_or(|s| s.is_empty()) {
                bail!("{name}: protocol {:?} requires base_url", r.protocol);
            }
        }
        // anthropic/gemini have default base_urls
        Protocol::Anthropic | Protocol::Gemini => {}
        Protocol::Scripted => {
            if r.script.is_none() {
                bail!("{name}: protocol scripted requires script path");
            }
            return Ok(());
        }
    }
    if let Some(h) = &r.session_header
        && (h.trim().is_empty() || reqwest::header::HeaderName::from_bytes(h.as_bytes()).is_err())
    {
        bail!("{name}: session_header {h:?} is not a valid HTTP header name");
    }
    let mut seen_headers = std::collections::BTreeSet::new();
    for h in r.extra_headers.keys() {
        let lower = h.to_ascii_lowercase();
        if !seen_headers.insert(lower) {
            bail!("{name}: duplicate extra_headers key differing only by case: {h:?}");
        }
    }
    if r.protocol.is_http() && r.api_key_env.as_deref().unwrap_or_default().is_empty() {
        bail!("{name}: protocol {:?} requires api_key_env", r.protocol);
    }
    Ok(())
}

/// >1 configured scouts requires one `panel.focuses` entry per scout.
pub(crate) fn check_lane_cardinality(focuses: usize, scouts: usize) -> Result<()> {
    if scouts > 1 && scouts != focuses {
        bail!(
            "panel: {focuses} focuses but {scouts} scouts (must be equal, or use a single scout)"
        );
    }
    Ok(())
}

/// At least one route in the chain needs usable credentials.
fn check_route_credentials(
    name: &str,
    r: &ModelRoute,
    is_set: &dyn Fn(&str) -> bool,
) -> Result<()> {
    if r.routes().any(|route| route.credentials_available(is_set)) {
        return Ok(());
    }
    if r.protocol.is_http() {
        let env = r.api_key_env.as_deref().unwrap_or_default();
        if !env.is_empty() && !is_set(env) {
            bail!(
                "models.{name}: api_key_env {env} is not set (or empty) in the environment; no fallback has usable credentials"
            );
        }
    }
    Ok(())
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        Self::parse(&text, &path.display().to_string())
    }

    /// Load an already-materialized internal config (such as the fix sandbox
    /// child config) without expanding `${VAR}` placeholders a second time.
    pub fn load_literal(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let label = path.display().to_string();
        let mut raw: serde_json::Value =
            serde_saphyr::from_str(&text).with_context(|| format!("invalid config {label}"))?;
        // Only the controller's materialized file has this metadata. Normal
        // repository YAML cannot supply redaction rules through this field.
        let secret_headers = raw
            .as_object_mut()
            .and_then(|o| o.remove("_secret_headers"));
        let mut cfg: Config =
            serde_json::from_value(raw).with_context(|| format!("invalid config {label}"))?;
        if let Some(values) = secret_headers {
            cfg.interpolated_extra_header_values = serde_json::from_value(values)?;
        }
        cfg.expand_and_validate()?;
        Ok(cfg)
    }

    /// Parse config text (`label` names its origin in errors).
    pub fn parse(text: &str, label: &str) -> Result<Self> {
        Self::parse_with_env(text, label, &|name| std::env::var(name).ok())
    }

    /// Explicit environment avoids mutating process-global credentials in a server.
    pub fn parse_with_env(
        text: &str,
        label: &str,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let mut raw: serde_json::Value =
            serde_saphyr::from_str(text).with_context(|| format!("invalid config {label}"))?;
        let github_env = match raw
            .get("github")
            .and_then(|g| g.get("token_env"))
            .and_then(|v| v.as_str())
        {
            Some(s) if s.contains("${") => expand_env_checked(s, env, Some("GITHUB_TOKEN"))?,
            Some(s) => s.to_owned(),
            None => "GITHUB_TOKEN".to_owned(),
        };
        if let Some(slot) = raw.get_mut("github").and_then(|g| g.get_mut("token_env"))
            && slot.is_string()
        {
            *slot = serde_json::Value::String(github_env.clone());
        }
        let written = raw.clone();
        let mut interpolated_headers = Vec::new();
        expand_json_strings(
            &mut raw,
            env,
            &github_env,
            false,
            true,
            &mut interpolated_headers,
        )?;
        let mut expanded = Vec::new();
        expanded_strings(&written, &raw, &mut expanded);
        let mut cfg: Config = serde_json::from_value(raw)
            .with_context(|| format!("invalid config {label}"))
            .map_err(|e| hide_expanded(e, &expanded))?;
        cfg.interpolated_extra_header_values = interpolated_headers;
        cfg.expand_and_validate()
            .map_err(|e| hide_expanded(e, &expanded))?;
        Ok(cfg)
    }

    pub fn find(path: Option<&Path>) -> Result<PathBuf> {
        if let Some(p) = path {
            return Ok(p.to_path_buf());
        }
        let d = Path::new("./revera.yaml");
        if d.exists() {
            return Ok(d.to_path_buf());
        }
        bail!("no config: pass --config <path> or create ./revera.yaml");
    }

    fn expand_and_validate(&mut self) -> Result<()> {
        for focus in &self.panel.focuses {
            if focus != "general"
                && !focus
                    .split(',')
                    .all(|s| crate::playbook::valid_name(s.trim()))
            {
                bail!(
                    "panel.focuses entry {focus:?}: expected general or comma-separated skill names"
                );
            }
        }
        if self.review.notes.chars().count() > crate::guidance::MAX_NOTES_CHARS {
            bail!("review.notes must be at most 8000 characters");
        }
        for (name, limit) in [
            (
                "max_searches_per_review",
                self.web_search.max_searches_per_review,
            ),
            ("max_reads_per_review", self.web_search.max_reads_per_review),
        ] {
            if !(1..=32).contains(&limit) {
                bail!("web_search.{name} must be between 1 and 32");
            }
        }
        let m = &self.github.summary_marker;
        if !(m.starts_with("<!-- revera") && m.trim_end().ends_with("-->")) {
            bail!(
                "github.summary_marker must be an HTML comment starting with '<!-- revera' (got {m:?})"
            );
        }
        for name in self.model_presets.keys() {
            check_preset_name(name)?;
        }
        self.models.finalize();
        for models in self.model_presets.values_mut() {
            models.finalize();
        }
        for (name, r) in self.all_named_routes() {
            check_route_shape(&name, r)?;
        }
        Ok(())
    }

    /// Top-level routes of `models` and every preset, with their config paths.
    fn all_named_routes(&self) -> Vec<(String, &ModelRoute)> {
        let presets = self
            .model_presets
            .iter()
            .map(|(name, models)| (format!("model_presets.{name}"), models));
        std::iter::once(("models".to_string(), &self.models))
            .chain(presets)
            .flat_map(|(prefix, models)| {
                models
                    .named_routes()
                    .into_iter()
                    .map(move |(name, route)| (format!("{prefix}.{name}"), route))
            })
            .collect()
    }

    /// Replace `models` with a preset. [`PRIMARY_MODELS`] keeps `models`.
    pub fn apply_model_preset(&mut self, name: &str) -> Result<()> {
        if name == PRIMARY_MODELS {
            return Ok(());
        }
        let Some(models) = self.model_presets.get(name) else {
            let known: Vec<_> = self.model_presets.keys().map(String::as_str).collect();
            bail!(
                "unknown model preset {name:?} (configured: {})",
                if known.is_empty() {
                    "none".into()
                } else {
                    known.join(", ")
                }
            );
        };
        self.models = models.clone();
        Ok(())
    }

    /// Every destination this config sends a key to: the config path, the
    /// address, the key's variable and the headers, which can route a request too.
    pub(crate) fn destinations(&self) -> Vec<Destination<'_>> {
        let mut all = vec![];
        for (name, primary) in self.all_named_routes() {
            for route in primary.routes() {
                all.push(Destination {
                    field: name.clone(),
                    url: match route.protocol {
                        Protocol::Scripted => None,
                        Protocol::Anthropic => route.base_url.as_deref().or(Some(ANTHROPIC_URL)),
                        Protocol::Gemini => route.base_url.as_deref().or(Some(GEMINI_URL)),
                        _ => route.base_url.as_deref(),
                    },
                    key: route.api_key_env.as_deref().unwrap_or_default(),
                    headers: route
                        .extra_headers
                        .iter()
                        .map(|(k, v)| (k.to_ascii_lowercase(), v.as_str()))
                        .chain(
                            route
                                .session_header
                                .iter()
                                .filter(|h| !h.eq_ignore_ascii_case("x-opencode-session"))
                                .map(|h| (h.to_ascii_lowercase(), "session")),
                        )
                        .collect(),
                });
            }
        }
        for (field, endpoint) in [
            ("vera.embedding", &self.vera.embedding),
            ("vera.reranker", &self.vera.reranker),
        ] {
            if let Some(endpoint) = endpoint {
                all.push(Destination {
                    field: field.into(),
                    url: Some(&endpoint.base_url),
                    key: &endpoint.api_key_env,
                    headers: vec![],
                });
            }
        }
        all
    }

    /// Every configured credential environment variable name (including
    /// fallback routes, Vera endpoints, and enabled web search).
    pub fn credential_env_names(&self) -> Vec<String> {
        let mut names = std::collections::BTreeSet::new();
        for (_, primary) in self.all_named_routes() {
            for route in primary.routes() {
                if let Some(env) = &route.api_key_env
                    && !env.is_empty()
                {
                    names.insert(env.clone());
                }
            }
        }
        if let Some(e) = &self.vera.embedding {
            names.insert(e.api_key_env.clone());
        }
        if let Some(e) = &self.vera.reranker {
            names.insert(e.api_key_env.clone());
        }
        if self.web_search.enabled && !self.web_search.api_key_env.is_empty() {
            names.insert(self.web_search.api_key_env.clone());
        }
        names.into_iter().collect()
    }

    pub(crate) fn selected_header_secrets<'a>(&self, route: &'a ModelRoute) -> Vec<&'a String> {
        route
            .routes()
            .flat_map(|r| r.extra_headers.values())
            .filter(|v| self.interpolated_extra_header_values.contains(v))
            .collect()
    }

    /// Register credential-bearing custom header values with the redactor
    /// (call after trust checks). Registers values produced by `${VAR}`
    /// interpolation plus headers whose names indicate credentials, leaving
    /// ordinary values such as `application/json` unredacted.
    pub fn register_extra_header_secrets(&self) {
        for value in &self.interpolated_extra_header_values {
            crate::redact::register(value);
        }
        for (_, primary) in self.all_named_routes() {
            for route in primary.routes() {
                for (name, value) in &route.extra_headers {
                    if is_sensitive_header_name(name) {
                        crate::redact::register(value);
                    }
                }
            }
        }
    }

    /// The validator route a run would use: explicit validator, else the
    /// investigator route re-run in a fresh context.
    pub fn effective_validator(&self) -> &ModelRoute {
        self.models
            .validator
            .as_ref()
            .unwrap_or(&self.models.investigator)
    }

    /// Resolve CLI overrides before the built-in deep baseline-to-panel rule.
    /// User-defined profiles named deep do not opt into this rule.
    pub fn effective_strategy(&self, strategy: Option<Strategy>) -> Strategy {
        match strategy.unwrap_or(self.review.strategy) {
            Strategy::Baseline if self.builtin_deep => Strategy::Panel,
            strategy => strategy,
        }
    }

    pub fn effective_fixer(&self) -> &ModelRoute {
        self.models
            .fixer
            .as_ref()
            .unwrap_or(&self.models.investigator)
    }

    pub fn effective_fix_verifier(&self) -> &ModelRoute {
        self.models
            .fix_verifier
            .as_ref()
            .unwrap_or_else(|| self.effective_validator())
    }

    /// True when no explicit validator is configured (inherits investigator).
    pub fn validator_inherited(&self) -> bool {
        self.models.validator.is_none()
    }

    /// Panel cardinality rule used by `doctor` and the panel pipeline.
    pub fn check_panel_lanes(&self) -> Result<()> {
        let n = self.models.scouts.as_ref().map_or(0, |s| s.len());
        check_lane_cardinality(self.panel.focuses.len(), n)
    }

    /// Credential check for only the routes `strategy` would actually use:
    /// always the investigator, plus the effective validator when
    /// `review.validate`, plus the strategy's extra routes.
    pub fn validate_for(&self, strategy: Strategy) -> Result<()> {
        self.validate_for_with_env(strategy, &env_is_set)
    }

    pub fn validate_for_with_env(
        &self,
        strategy: Strategy,
        is_set: &dyn Fn(&str) -> bool,
    ) -> Result<()> {
        check_route_credentials("investigator", &self.models.investigator, is_set)?;
        if self.review.validate {
            check_route_credentials("validator", self.effective_validator(), is_set)?;
        }
        match strategy {
            Strategy::Baseline => {}
            Strategy::Delegated => {
                if let Some(l) = &self.models.lead {
                    check_route_credentials("lead", l, is_set)?;
                }
                if let Some(ws) = &self.models.workers {
                    for (i, w) in ws.iter().enumerate() {
                        check_route_credentials(&format!("workers[{i}]"), w, is_set)?;
                    }
                }
            }
            Strategy::Panel => {
                self.check_panel_lanes()?;
                if let Some(ss) = &self.models.scouts {
                    for s in ss.iter() {
                        check_route_credentials(&format!("scouts.{}", s.name), &s.route, is_set)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Publication precondition: comments are only ever published from a
    /// run whose candidates went through fresh-context validation.
    pub fn check_publication(&self, publish: PublishMode) -> Result<()> {
        if publish == PublishMode::Comment && !self.review.validate {
            bail!(
                "review.validate=false is evaluation-only and cannot be combined with publish = comment"
            );
        }
        Ok(())
    }

    /// Trust checks that must pass before any credential is resolved:
    /// endpoints must be https (plain http only to loopback), credential
    /// env var names must be well-formed and must not name the GitHub
    /// token, and in event mode the Vera executable must not be a
    /// repository-relative path (PR content must never be executed).
    pub fn check_trust(&self, event_mode: bool) -> Result<()> {
        if self.review.notes.chars().count() > crate::guidance::MAX_NOTES_CHARS {
            bail!("review.notes must be at most 8000 characters");
        }
        let gh = self.github.token_env.as_str();
        let check_env =
            |what: &str, env: &str| -> Result<()> { check_credential_env(what, env, gh) };
        if !is_env_name(gh) {
            // The value may be a pasted token, so don't echo it.
            bail!(
                "github.token_env: use the name of an environment variable (letters, digits and _, not starting with a digit), not the token itself"
            );
        }
        if self.web_search.enabled && !self.web_search.api_key_env.is_empty() {
            check_env("web_search.api_key_env", &self.web_search.api_key_env)?;
        }
        let routes = self.all_named_routes().into_iter().flat_map(|(name, r)| {
            r.routes().enumerate().map(move |(i, route)| {
                let name = if i == 0 {
                    name.clone()
                } else {
                    format!("{name}.fallback[{}]", i - 1)
                };
                (name, route)
            })
        });
        for (name, r) in routes {
            if !r.protocol.is_http() {
                continue;
            }
            if let Some(u) = &r.base_url {
                check_endpoint_url(&format!("{name}.base_url"), u, event_mode)?;
            }
            if let Some(env) = &r.api_key_env {
                check_env(&format!("{name}.api_key_env"), env)?;
            }
        }
        if self.vera.enabled {
            for (name, e) in [
                ("vera.embedding", &self.vera.embedding),
                ("vera.reranker", &self.vera.reranker),
            ] {
                if let Some(e) = e {
                    check_endpoint_url(&format!("{name}.base_url"), &e.base_url, event_mode)?;
                    check_env(&format!("{name}.api_key_env"), &e.api_key_env)?;
                    if let Some(p) = &e.endpoint_path
                        && (!p.starts_with('/')
                            || p.starts_with("//")
                            || p.contains("://")
                            || p.contains("..")
                            || p.contains(['\\', '?', '#'])
                            || p.chars().any(char::is_control))
                    {
                        bail!("{name}.endpoint_path must be an absolute path like /rerank");
                    }
                }
            }
            if let Some(e) = &self.vera.embedding
                && (e.protocol.is_some()
                    || e.endpoint_path.is_some()
                    || e.return_documents.is_some()
                    || e.candidates.is_some()
                    || e.max_doc_chars.is_some())
            {
                bail!(
                    "vera.embedding: protocol/endpoint_path/return_documents/candidates/max_doc_chars apply to vera.reranker only"
                );
            }
            if let Some(r) = &self.vera.reranker
                && r.candidates == Some(0)
            {
                bail!("vera.reranker.candidates must be a positive integer");
            }
            if let Some(r) = &self.vera.reranker
                && (r.max_concurrent_requests.is_some()
                    || r.max_in_flight_inputs.is_some()
                    || r.timeout_secs.is_some())
            {
                bail!(
                    "vera.reranker: max_concurrent_requests/max_in_flight_inputs/timeout_secs apply to vera.embedding only"
                );
            }
            if let Some(e) = &self.vera.embedding {
                for (k, v) in [
                    ("max_concurrent_requests", e.max_concurrent_requests),
                    ("max_in_flight_inputs", e.max_in_flight_inputs),
                    ("timeout_secs", e.timeout_secs),
                ] {
                    if v == Some(0) {
                        bail!("vera.embedding.{k} must be a positive integer");
                    }
                    if v.is_some() && self.vera.backend != VeraBackend::Api {
                        bail!("vera.embedding.{k} applies to vera.backend: api only");
                    }
                }
            }
            if self.vera.backend == VeraBackend::Api && self.vera.embedding.is_none() {
                bail!("vera.backend: api requires vera.embedding");
            }
            if event_mode {
                let exe = Path::new(&self.vera.executable);
                if !exe.is_absolute() && self.vera.executable.contains(['/', '\\']) {
                    bail!(
                        "vera.executable {:?} is repository-relative; in event mode it must be a bare command name or an absolute path",
                        self.vera.executable
                    );
                }
                if let Some(h) = &self.vera.home
                    && !h.is_absolute()
                {
                    bail!("vera.home must be an absolute path in event mode");
                }
            }
        }
        Ok(())
    }

    /// Review-affecting configuration, hashed into the review identity so a
    /// stored result is only reused when the same review would run again.
    /// Contains no secrets: credential values and their env var names stay out.
    pub fn review_fingerprint(&self, strategy: &str) -> serde_json::Value {
        fn route(r: &ModelRoute) -> serde_json::Value {
            // header names only: values may be interpolated from env vars
            let mut headers: Vec<&str> = r.extra_headers.keys().map(String::as_str).collect();
            headers.sort_unstable();
            // Cache hints do not change model output, so toggling them must not invalidate stored reviews.
            let mut value = serde_json::json!({
                "extra_headers": headers,
                "session_header": r.session_header,
                "protocol": format!("{:?}", r.protocol).to_lowercase(),
                "base_url": r.base_url.as_deref().map(identity_url),
                "model": r.model,
                "max_output_tokens": r.max_output_tokens,
                "timeout_secs": r.timeout_secs,
                "temperature": r.temperature,
                "reasoning": r.reasoning.effort().as_str(),
                "reasoning_budget": r.reasoning.effective_budget(),
                "reasoning_budget_explicit": r.reasoning.budget_tokens(),
                "reasoning_field": format!("{:?}", r.reasoning.field()).to_lowercase(),
                "script": r.script.as_ref().map(|p| p.to_string_lossy().to_string()),
            });
            if !r.fallback.is_empty() {
                value["fallback"] = r.fallback.iter().map(route).collect();
            }
            value
        }
        serde_json::json!({
            "engine": env!("CARGO_PKG_VERSION"),
            "prompts": crate::prompts::prompt_version(),
            "strategy": strategy,
            "max_findings": self.review.max_findings,
            "publish_uncertain": self.review.publish_uncertain,
            "min_severity": format!("{:?}", self.review.min_severity).to_lowercase(),
            "inline_min_severity": format!("{:?}", self.review.inline_min_severity).to_lowercase(),
            "validate": self.review.validate,
            "guidance": self.review.guidance.as_str(),
            "guidance_max_bytes": self.review.guidance_max_bytes,
            "notes": hex::encode(<sha2::Sha256 as sha2::Digest>::digest(self.review.notes.as_bytes())),
            "playbook": self.playbook.digest,
            "web_search": self.web_search,
            "concurrency": self.review.concurrency,
            "max_tool_output_bytes": self.review.max_tool_output_bytes,
            "max_diff_bytes": self.review.max_diff_bytes,
            "budget": {
                "agent_max_tool_calls": self.budget.agent_max_tool_calls,
                "validator_max_tool_calls": self.budget.validator_tool_calls(),
                "agent_max_seconds": self.budget.agent_max_seconds,
                "run_max_requests": self.budget.run_max_requests,
                "run_max_seconds": self.budget.run_max_seconds,
                "retries": self.budget.retries,
            },
            "delegated": {
                "max_questions": self.delegated.max_questions,
                "worker_max_tool_calls": self.delegated.worker_max_tool_calls,
                "worker_max_seconds": self.delegated.worker_max_seconds,
            },
            "panel": {
                "focuses": self.panel.focuses,
                "scout_max_tool_calls": self.scout_tool_calls(),
            },
            "investigator": route(&self.models.investigator),
            "validator": route(self.effective_validator()),
            "lead": self.models.lead.as_ref().map(route),
            "workers": self.models.workers.as_ref().map(|ws| ws.iter().map(route).collect::<Vec<_>>()),
            "scouts": self.models.scouts.as_ref().map(|ss| {
                ss.iter().map(|s| serde_json::json!({"name": s.name, "route": route(&s.route)})).collect::<Vec<_>>()
            }),
            "vera": {
                "enabled": self.vera.enabled,
                "index": self.vera.index_identity(),
                "reranker": self.vera.reranker_identity(),
            },
        })
    }

    /// Per-scout tool calls. A built-in deep review that became a panel only
    /// through a CLI strategy override still gives each pass the agent budget.
    pub fn scout_tool_calls(&self) -> u32 {
        if self.builtin_deep && !self.panel.scout_max_tool_calls_explicit {
            self.budget.agent_max_tool_calls
        } else {
            self.panel.scout_max_tool_calls
        }
    }

    /// Drop classes the loaded playbook disables from focuses Revera chose
    /// itself; explicitly configured focuses still fail on a disabled class.
    pub fn prune_disabled_focuses(&mut self) {
        if self.panel.focuses_explicit {
            return;
        }
        let enabled = self.playbook.names();
        let focuses: Vec<String> = self
            .panel
            .focuses
            .iter()
            .filter_map(|focus| {
                if focus == "general" {
                    return Some(focus.clone());
                }
                let kept: Vec<&str> = focus
                    .split(',')
                    .filter(|c| enabled.contains(&crate::pipeline::panel::canonical_class(c)))
                    .collect();
                (!kept.is_empty()).then(|| kept.join(","))
            })
            .collect();
        self.panel.focuses = focuses;
    }

    pub fn apply_profile(&mut self, name: &str) -> Result<()> {
        let builtin_deep = name == "deep" && !self.profiles.contains_key(name);
        let deep_panel = builtin_deep && self.review.strategy == Strategy::Baseline;
        let p = self
            .profiles
            .get(name)
            .cloned()
            .or_else(|| ProfileOverride::builtin(name, &self.budget, &self.review))
            .with_context(|| format!("unknown profile {name:?}"))?;
        self.builtin_deep = builtin_deep;
        if builtin_deep && !self.panel.focuses_explicit {
            self.panel.focuses = [
                "general",
                "logic,errors,state",
                "contracts,config,concurrency",
                "filesystem,subprocess,security,resources",
                "docs,tests",
            ]
            .into_iter()
            .map(str::to_string)
            .collect();
        }
        if let Some(r) = &p.review {
            if let Some(v) = r.strategy {
                self.review.strategy = v;
            }
            if let Some(v) = r.max_findings {
                self.review.max_findings = v;
            }
            if let Some(v) = r.publish {
                self.review.publish = v;
            }
            if let Some(v) = r.publish_uncertain {
                self.review.publish_uncertain = v;
            }
            if let Some(v) = r.concurrency {
                self.review.concurrency = v;
            }
            if let Some(v) = r.max_tool_output_bytes {
                self.review.max_tool_output_bytes = v;
            }
            if let Some(v) = r.max_diff_bytes {
                self.review.max_diff_bytes = v;
            }
            if let Some(v) = r.min_severity {
                self.review.min_severity = v;
            }
            if let Some(v) = r.inline_min_severity {
                self.review.inline_min_severity = v;
            }
            if let Some(v) = r.guidance {
                self.review.guidance = v;
            }
            if let Some(v) = &r.notes {
                self.review.notes.clone_from(v);
            }
        }
        let prev_agent_calls = self.budget.agent_max_tool_calls;
        let prev_agent_seconds = self.budget.agent_max_seconds;
        if let Some(b) = &p.budget {
            if let Some(v) = b.agent_max_tool_calls {
                self.budget.agent_max_tool_calls = v;
            }
            if let Some(v) = b.validator_max_tool_calls {
                self.budget.validator_max_tool_calls = v;
            }
            if let Some(v) = b.agent_max_seconds {
                self.budget.agent_max_seconds = v;
            }
            if let Some(v) = b.run_max_requests {
                self.budget.run_max_requests = v;
            }
            if let Some(v) = b.run_max_seconds {
                self.budget.run_max_seconds = v;
            }
            if let Some(v) = b.retries {
                self.budget.retries = v;
            }
        }
        // Only clamp strategy-specific per-agent ceilings when the profile
        // lowers the general per-agent limit; profiles like `deep` that leave
        // it unchanged preserve explicit worker caps.
        if self.budget.agent_max_tool_calls < prev_agent_calls {
            if !self.panel.scout_max_tool_calls_explicit {
                self.panel.scout_max_tool_calls = self
                    .panel
                    .scout_max_tool_calls
                    .min(self.budget.agent_max_tool_calls);
            }
            self.delegated.worker_max_tool_calls = self
                .delegated
                .worker_max_tool_calls
                .min(self.budget.agent_max_tool_calls);
        }
        if self.budget.agent_max_seconds < prev_agent_seconds {
            self.delegated.worker_max_seconds = self
                .delegated
                .worker_max_seconds
                .min(self.budget.agent_max_seconds);
        }
        if deep_panel && !self.panel.scout_max_tool_calls_explicit {
            self.panel.scout_max_tool_calls = self.budget.agent_max_tool_calls;
        }
        Ok(())
    }
}

// Leave headroom below the server's 55-minute hard limit for jobs.
const DEEP_MAX_SECONDS: u64 = 3000;

impl ProfileOverride {
    fn builtin(name: &str, budget: &BudgetConfig, review: &ReviewConfig) -> Option<Self> {
        let (calls, agent_seconds, run_seconds) = match name {
            "quick" => (
                (budget.agent_max_tool_calls / 2).max(1),
                (budget.agent_max_seconds / 2).max(30),
                (budget.run_max_seconds / 2).max(60),
            ),
            "deep" => (
                budget.agent_max_tool_calls,
                budget.agent_max_seconds,
                budget
                    .run_max_seconds
                    .saturating_mul(2)
                    .min(DEEP_MAX_SECONDS),
            ),
            _ => return None,
        };
        Some(Self {
            review: (name == "deep").then_some(ReviewOverride {
                strategy: (review.strategy == Strategy::Baseline).then_some(Strategy::Panel),
                max_diff_bytes: Some(review.max_diff_bytes.max(400000)),
                max_findings: Some(review.max_findings.max(20)),
                ..Default::default()
            }),
            budget: Some(BudgetOverride {
                agent_max_tool_calls: Some(calls),
                agent_max_seconds: Some(agent_seconds),
                run_max_seconds: Some(run_seconds),
                run_max_requests: (name == "deep")
                    .then_some(budget.run_max_requests.saturating_mul(3)),
                ..Default::default()
            }),
        })
    }
}

#[cfg(test)]
mod identity_tests {
    use super::Config;

    fn fallback_config() -> Config {
        Config::parse(
            r#"
models:
  investigator:
    protocol: openai-chat
    base_url: https://primary.example/v1
    api_key_env: PRIMARY_KEY
    model: primary
    fallback:
      - protocol: anthropic
        base_url: https://fallback.example/v1?key=private-value
        api_key_env: BACKUP_KEY
        extra_headers: {x-private: private-header}
        model: backup
vera: {enabled: false}
"#,
            "fallback-test",
        )
        .unwrap()
    }

    #[test]
    fn validator_tool_calls_never_exceed_the_agent_budget() {
        let mut budget = super::BudgetConfig::default();
        assert_eq!(budget.validator_tool_calls(), 12);
        budget.agent_max_tool_calls = 5;
        assert_eq!(budget.validator_tool_calls(), 5);
        budget.agent_max_tool_calls = 50;
        budget.validator_max_tool_calls = 30;
        assert_eq!(budget.validator_tool_calls(), 30);
    }

    #[test]
    fn fallback_inheritance_credentials_fingerprint_and_index_identity() {
        let cfg = fallback_config();
        assert!(cfg.validator_inherited());
        assert_eq!(cfg.effective_validator().fallback[0].model, "backup");
        cfg.validate_for_with_env(super::Strategy::Baseline, &|name| name == "BACKUP_KEY")
            .unwrap();
        cfg.validate_for_with_env(super::Strategy::Baseline, &|name| name == "PRIMARY_KEY")
            .unwrap();
        let error = cfg
            .validate_for_with_env(super::Strategy::Baseline, &|_| false)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no fallback has usable credentials")
        );
        let fingerprint = cfg.review_fingerprint("baseline");
        let text = fingerprint.to_string();
        for secret in [
            "PRIMARY_KEY",
            "BACKUP_KEY",
            "private-value",
            "private-header",
        ] {
            assert!(!text.contains(secret), "{text}");
        }
        let mut changed = cfg.clone();
        changed.models.investigator.fallback[0].model = "changed-backup".into();
        assert_ne!(fingerprint, changed.review_fingerprint("baseline"));
        assert_eq!(cfg.vera.index_key(), changed.vera.index_key());
        changed.models.investigator.fallback[0].model = "backup".into();
        changed.models.investigator.fallback[0].base_url =
            Some("https://fallback.example/v1?key=another-secret".into());
        changed.models.investigator.fallback[0].api_key_env = Some("OTHER_KEY".into());
        changed.models.investigator.fallback[0]
            .extra_headers
            .insert("x-private".into(), "another-header".into());
        assert_eq!(fingerprint, changed.review_fingerprint("baseline"));
        let mut validator = cfg.models.investigator.clone();
        validator.fallback.clear();
        changed.models.validator = Some(validator);
        assert!(changed.effective_validator().fallback.is_empty());
    }

    const PRESETS: &str = r#"
models:
  investigator:
    protocol: openai-chat
    base_url: https://primary.example/v1
    api_key_env: PRIMARY_KEY
    model: everyday
model_presets:
  strong:
    investigator:
      protocol: anthropic
      base_url: https://strong.example
      api_key_env: STRONG_KEY
      model: careful
"#;

    #[test]
    fn model_presets_replace_the_whole_models_block() {
        let config = Config::parse(PRESETS, "test").unwrap();
        assert!(
            config
                .credential_env_names()
                .contains(&"STRONG_KEY".to_string())
        );
        let mut primary = config.clone();
        primary.apply_model_preset("primary").unwrap();
        assert_eq!(primary.models.investigator.model, "everyday");
        let mut strong = config.clone();
        strong.apply_model_preset("strong").unwrap();
        assert_eq!(strong.models.investigator.model, "careful");
        assert_eq!(strong.effective_validator().model, "careful");
        let error = config
            .clone()
            .apply_model_preset("missing")
            .unwrap_err()
            .to_string();
        assert!(error.contains("configured: strong"), "{error}");
        // Only the selected models need their credential.
        let only = |name: &'static str| move |env: &str| env == name;
        config
            .validate_for_with_env(config.review.strategy, &only("PRIMARY_KEY"))
            .unwrap();
        strong
            .validate_for_with_env(config.review.strategy, &only("STRONG_KEY"))
            .unwrap();
    }

    #[test]
    fn model_presets_get_the_same_checks_as_models() {
        for name in ["primary", "deep", "help", "Strong", "a b", "-x", ""] {
            let yaml = PRESETS.replace("  strong:", &format!("  {name:?}:"));
            assert!(Config::parse(&yaml, "test").is_err(), "{name}");
        }
        let nested = PRESETS.replace(
            "      model: careful\n",
            "      model: careful\n      base_url: not-a-url\n",
        );
        assert!(Config::parse(&nested, "test").is_err());
        let insecure = PRESETS.replace("https://strong.example", "http://strong.example");
        let error = match Config::parse(&insecure, "test") {
            Ok(config) => config.check_trust(true).unwrap_err(),
            Err(error) => error,
        };
        assert!(
            format!("{error:#}").contains("model_presets.strong.investigator"),
            "{error:#}"
        );
    }

    #[test]
    fn fallback_shape_nesting_expansion_and_trust_are_checked() {
        let cfg = fallback_config();
        cfg.check_trust(true).unwrap();
        let mut forbidden = cfg.clone();
        forbidden.models.investigator.fallback[0].api_key_env = Some("GITHUB_TOKEN".into());
        assert!(
            forbidden
                .check_trust(true)
                .unwrap_err()
                .to_string()
                .contains("fallback[0]")
        );
        forbidden = cfg.clone();
        forbidden.models.investigator.fallback[0].base_url =
            Some("http://untrusted.example".into());
        assert!(forbidden.check_trust(true).is_err());
        let template = r#"
models:
  investigator:
    protocol: scripted
    model: primary
    script: unused.json
    fallback:
      - protocol: openai-chat
        model: backup
        api_key_env: BACKUP_KEY
        base_url: https://api.opencode.ai/v1
"#;
        let expanded = Config::parse(template, "fallback").unwrap();
        assert_eq!(
            expanded.models.investigator.fallback[0]
                .session_header
                .as_deref(),
            Some("x-opencode-session")
        );
        for field in ["fallback: []", "unexpected: true"] {
            assert!(Config::parse(&format!("{template}        {field}\n"), "fallback").is_err());
        }
        assert!(
            Config::parse(
                &template.replace("        base_url: https://api.opencode.ai/v1\n", ""),
                "fallback"
            )
            .is_err()
        );
    }

    #[test]
    fn query_values_do_not_enter_review_or_cache_identity() {
        let template = |value: &str, name: &str| {
            format!(
                r#"
models:
  investigator:
    protocol: openai-chat
    base_url: "https://api.example.com/v1?{name}={value}&tenant=x#fragment"
    api_key_env: IDENTITY_TEST_KEY
    model: test
vera: {{enabled: false}}
"#
            )
        };
        let first = Config::parse(&template("sensitive-alpha", "key"), "identity-test").unwrap();
        let second = Config::parse(&template("sensitive-beta", "key"), "identity-test").unwrap();
        let first_fp = first.review_fingerprint("baseline");
        assert_eq!(first_fp, second.review_fingerprint("baseline"));
        assert!(!first_fp.to_string().contains("sensitive-alpha"));
        assert!(!first_fp.to_string().contains("sensitive-beta"));
        assert_eq!(
            crate::pipeline::cache_key(&first, "baseline", "investigator", None),
            crate::pipeline::cache_key(&second, "baseline", "investigator", None)
        );
        let changed_name =
            Config::parse(&template("sensitive-alpha", "token"), "identity-test").unwrap();
        assert_ne!(first_fp, changed_name.review_fingerprint("baseline"));
    }
}
