use crate::diff::DiffSet;
use crate::provider::ToolSpec;
use crate::vera::VeraClient;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

/// Per-call cap for local git-backed tools.
const LOCAL_TOOL_TIMEOUT: Duration = Duration::from_secs(30);

/// Lightweight per-tool telemetry: counts, errors, and cumulative latency.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolStat {
    pub name: String,
    pub calls: u64,
    pub errors: u64,
    pub latency_ms: u64,
    /// External request attempts, by serving backend; no queries or URLs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub backends: BTreeMap<String, crate::web::BackendStat>,
}

#[derive(Default)]
struct Stats {
    by_tool: BTreeMap<String, ToolStat>,
    /// distinct repository files read via `read_file`
    files_read: std::collections::BTreeSet<String>,
    skills_read: std::collections::BTreeSet<String>,
}

/// Cancellation is an error too: record a tool batch cut by an agent deadline.
struct CallRecord<'a> {
    stats: &'a Mutex<Stats>,
    name: &'a str,
    start: Instant,
    error: bool,
}

impl Drop for CallRecord<'_> {
    fn drop(&mut self) {
        let mut stats = self.stats.lock().unwrap();
        let entry = stats
            .by_tool
            .entry(self.name.into())
            .or_insert_with(|| ToolStat {
                name: self.name.into(),
                ..Default::default()
            });
        entry.calls += 1;
        entry.errors += u64::from(self.error);
        entry.latency_ms += self.start.elapsed().as_millis() as u64;
    }
}

pub struct ToolBox {
    pub repo_root: PathBuf,
    pub diff: Arc<DiffSet>,
    pub vera: Arc<VeraClient>,
    pub max_output_bytes: usize,
    vera_disabled: Mutex<Option<String>>,
    /// vera.enabled=false: vera_* tools are not offered at all.
    hide_vera: bool,
    /// When set, only these tool names are exposed/callable.
    allowed: Option<Vec<String>>,
    stats: Arc<Mutex<Stats>>,
    /// Reviewed head commit: file reads come from this immutable tree
    /// (tracked regular files only) rather than the working directory.
    head: Option<String>,
    skill_base: Option<String>,
    skills: Vec<crate::guidance::Skill>,
    guidance_block: String,
    /// Corpus policy shared with Vera indexing and lexical tools.
    excluded: globset::GlobSet,
    /// Vera indexes the working tree, so hits may include paths absent at head.
    head_files: Arc<OnceCell<HashSet<String>>>,
    web: Option<Arc<crate::web::WebResearch>>,
    web_validation: bool,
}

/// Largest file `read_file` will load.
const MAX_READ_BYTES: usize = 4 * 1024 * 1024;

pub fn glob_set<S: AsRef<str>>(globs: &[S]) -> globset::GlobSet {
    let mut b = globset::GlobSetBuilder::new();
    for g in globs {
        let g = g.as_ref();
        match globset::GlobBuilder::new(g)
            .literal_separator(false)
            .case_insensitive(true)
            .build()
        {
            Ok(gl) => {
                b.add(gl);
            }
            Err(e) => tracing::warn!("ignoring invalid exclude glob {g:?}: {e}"),
        }
    }
    b.build().unwrap_or_else(|_| globset::GlobSet::empty())
}

/// Shared, cached, case-insensitive, ancestor-aware sensitivity check covering
/// `SENSITIVE_GLOBS` and internal Revera/Vera/Git directories.
pub fn is_sensitive_path(path: &str) -> bool {
    static SENSITIVE: std::sync::OnceLock<globset::GlobSet> = std::sync::OnceLock::new();
    if ToolBox::is_internal_path(path) {
        return true;
    }
    let set = SENSITIVE.get_or_init(|| glob_set(crate::config::SENSITIVE_GLOBS));
    std::path::Path::new(path)
        .ancestors()
        .any(|p| !p.as_os_str().is_empty() && set.is_match(p))
}

fn obj_schema(props: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
    })
}

pub fn terminal_submit_findings_spec() -> ToolSpec {
    submit_findings_spec(&crate::playbook::Playbook::builtin())
}

pub fn submit_findings_spec(playbook: &crate::playbook::Playbook) -> ToolSpec {
    ToolSpec {
        name: "submit_findings".into(),
        description: "Submit the final candidate findings and finish. Call exactly once.".into(),
        parameters: obj_schema(
            json!({
                "findings": {"type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "defect_key": {"type": "string"},
                        "category": {"type": "string", "description": format!("Defect class: {}, other", playbook.names().join(", "))},
                        "severity": {"type": "string", "enum": ["high","medium","low"]},
                        "file": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "end_line": {"type": "integer"},
                        "title": {"type": "string"},
                        "claim": {"type": "string"},
                        "trigger": {"type": "string"},
                        "impact": {"type": "string"},
                        "introduced_by_change": {"type": "boolean"},
                        "supporting_evidence": {"type": "array", "items": {"type": "object",
                            "properties": {"path": {"type": "string"}, "start_line": {"type": "integer"}, "end_line": {"type": "integer"}, "note": {"type": "string"}},
                            "required": ["path"]}},
                        "counterevidence_checked": {"type": "array", "items": {"type": "string"}},
                        "suggested_fix": {"type": "string"},
                    },
                    "required": ["defect_key","severity","file","start_line","title","claim"],
                }},
                "coverage": {"type": "string"},
                "not_checked": {"type": "array", "items": {"type": "string"}},
            }),
            &["findings", "coverage"],
        ),
    }
}

/// Delegated-mode lead planning terminal tool.
pub fn terminal_submit_plan_spec() -> ToolSpec {
    ToolSpec {
        name: "submit_plan".into(),
        description: "Submit the investigation plan. Call exactly once.".into(),
        parameters: obj_schema(
            json!({
                "questions": {"type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "question": {"type": "string"},
                        "symbols": {"type": "array", "items": {"type": "string"}},
                        "expected_evidence": {"type": "string"},
                        "stop_condition": {"type": "string"},
                        "files_hint": {"type": "array", "items": {"type": "string"}},
                    },
                    "required": ["id","question","symbols","expected_evidence","stop_condition"],
                }},
                "note": {"type": "string"},
            }),
            &["questions"],
        ),
    }
}

/// Delegated-mode worker terminal tool.
pub fn terminal_submit_worker_result_spec() -> ToolSpec {
    submit_worker_result_spec(&crate::playbook::Playbook::builtin())
}

pub fn submit_worker_result_spec(playbook: &crate::playbook::Playbook) -> ToolSpec {
    ToolSpec {
        name: "submit_worker_result".into(),
        description: "Submit your answer to the assigned question. Call exactly once.".into(),
        parameters: obj_schema(
            json!({
                "result": {"type": "string", "enum": ["answered","blocked","no_issue","complete"]},
                "blocked_reason": {"type": "string"},
                "answer": {"type": "string"},
                "evidence": {"type": "array", "items": {"type": "object",
                    "properties": {"path": {"type": "string"}, "start_line": {"type": "integer"}, "end_line": {"type": "integer"}, "note": {"type": "string"}},
                    "required": ["path"]}},
                "candidate_findings": submit_findings_spec(playbook).parameters["properties"]["findings"].clone(),
                "gaps": {"type": "array", "items": {"type": "string"}},
            }),
            &["result", "answer"],
        ),
    }
}

pub fn terminal_submit_verdict_spec() -> ToolSpec {
    ToolSpec {
        name: "submit_verdict".into(),
        description: "Submit the validation verdict for one candidate finding. Call exactly once."
            .into(),
        parameters: obj_schema(
            json!({
                "validation_status": {"type": "string", "enum": ["accepted","rejected","uncertain"]},
                "counterevidence_checked": {"type": "array", "items": {"type": "string"}},
                "severity": {"type": "string", "enum": ["high","medium","low"]},
                "start_line": {"type": "integer"},
                "end_line": {"type": "integer"},
                "rationale": {"type": "string"},
                "fix": {"type": "string", "description": "Remedy you verified against the code; omit unless you checked it"},
            }),
            &["validation_status", "rationale"],
        ),
    }
}

impl ToolBox {
    pub fn reviewed_head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    pub fn new(
        repo_root: PathBuf,
        diff: Arc<DiffSet>,
        vera: Arc<VeraClient>,
        max_output_bytes: usize,
    ) -> Self {
        let excluded = glob_set(&vera.exclude);
        Self {
            repo_root,
            diff,
            vera,
            max_output_bytes,
            vera_disabled: Mutex::new(None),
            hide_vera: false,
            allowed: None,
            stats: Arc::new(Mutex::new(Stats::default())),
            head: None,
            skill_base: None,
            skills: vec![],
            guidance_block: String::new(),
            excluded,
            head_files: Arc::new(OnceCell::new()),
            web: None,
            web_validation: false,
        }
    }

    /// Serve file reads from the tracked tree of `head` (a full object id).
    pub fn with_head(mut self, head: &str) -> Self {
        self.head = Some(head.to_string());
        self
    }

    pub fn with_skills(mut self, base: &str, skills: &[crate::guidance::Skill]) -> Self {
        self.skill_base = Some(base.to_owned());
        self.skills = skills.to_vec();
        self
    }

    pub fn with_guidance(mut self, guidance: &crate::guidance::Guidance) -> Self {
        self.guidance_block = guidance.prompt_block();
        if guidance.mode == "skills" {
            self = self.with_skills(&guidance.base, &guidance.skills);
        }
        self
    }

    pub fn guidance_prompt(&self) -> &str {
        &self.guidance_block
    }

    pub fn skills_read(&self) -> Vec<String> {
        self.stats
            .lock()
            .unwrap()
            .skills_read
            .iter()
            .cloned()
            .collect()
    }

    pub fn with_web(mut self, web: Option<Arc<crate::web::WebResearch>>) -> Self {
        self.web = web;
        self
    }

    /// Fresh validators share limits and IDs, not investigator conversations.
    pub fn for_validation(&self) -> Self {
        let names = self.specs();
        let mut toolbox =
            self.restricted(&names.iter().map(|s| s.name.as_str()).collect::<Vec<_>>());
        toolbox.web_validation = true;
        toolbox
    }

    /// Planning/synthesis cannot acquire outbound access even by calling a name.
    pub fn without_web(&self) -> Self {
        let mut toolbox = self.restricted(
            &self
                .specs()
                .iter()
                .filter(|s| !s.name.starts_with("web_"))
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
        );
        toolbox.web = None;
        toolbox
    }

    /// Whether the content policy hides `path` from every model surface.
    pub fn is_excluded(&self, path: &str) -> bool {
        is_sensitive_path(path)
            || std::path::Path::new(path)
                .ancestors()
                .any(|p| !p.as_os_str().is_empty() && self.excluded.is_match(p))
    }

    /// Snapshot of per-tool telemetry, sorted by tool name.
    pub fn tool_stats(&self) -> Vec<ToolStat> {
        self.stats
            .lock()
            .unwrap()
            .by_tool
            .values()
            .cloned()
            .map(|mut stat| {
                if let Some(web) = &self.web {
                    stat.backends = web.stats(&stat.name);
                }
                stat
            })
            .collect()
    }

    /// Number of distinct files read with `read_file`.
    pub fn files_read(&self) -> usize {
        self.stats.lock().unwrap().files_read.len()
    }

    /// A toolbox exposing only the named tools (e.g. synthesis gets read-only
    /// file access and nothing else).
    pub fn restricted(&self, names: &[&str]) -> ToolBox {
        ToolBox {
            repo_root: self.repo_root.clone(),
            diff: self.diff.clone(),
            vera: self.vera.clone(),
            max_output_bytes: self.max_output_bytes,
            vera_disabled: Mutex::new(self.vera_disabled.lock().unwrap().clone()),
            hide_vera: self.hide_vera,
            allowed: Some(names.iter().map(|s| s.to_string()).collect()),
            stats: self.stats.clone(),
            head: self.head.clone(),
            skill_base: self.skill_base.clone(),
            skills: self.skills.clone(),
            guidance_block: self.guidance_block.clone(),
            excluded: self.excluded.clone(),
            head_files: self.head_files.clone(),
            web: self.web.clone(),
            web_validation: self.web_validation,
        }
    }

    /// After index/retrieval setup fails, vera_* tools fail fast instead of
    /// re-invoking vera on every call.
    pub fn disable_vera(&self, reason: String) {
        *self.vera_disabled.lock().unwrap() = Some(reason);
    }

    /// vera.enabled=false: drop vera_* tools from specs entirely.
    pub fn hide_vera_tools(&mut self) {
        self.hide_vera = true;
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut all: Vec<ToolSpec> = vec![
            ToolSpec {
                name: "read_file".into(),
                description:
                    "Read numbered lines of a file at the PR head. Max 400 lines per call.".into(),
                parameters: obj_schema(
                    json!({
                        "path": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "end_line": {"type": "integer"},
                    }),
                    &["path"],
                ),
            },
            ToolSpec {
                name: "list_changed_files".into(),
                description: "List files changed in this PR with status and +/- counts.".into(),
                parameters: obj_schema(json!({}), &[]),
            },
            ToolSpec {
                name: "diff_context".into(),
                description: "Show the diff hunk containing a head-side line of a changed file."
                    .into(),
                parameters: obj_schema(
                    json!({
                        "path": {"type": "string"},
                        "line": {"type": "integer"},
                    }),
                    &["path", "line"],
                ),
            },
            ToolSpec {
                name: "grep_repo".into(),
                description: "Regex (ERE) search over all tracked files at the PR head, independent of the semantic index. Use to find callers, usages and definitions anywhere in the repository. Output: path:line:text.".into(),
                parameters: obj_schema(
                    json!({
                        "pattern": {"type": "string"},
                        "path_glob": {"type": "string", "description": "optional glob, e.g. src/**/*.rs"},
                        "limit": {"type": "integer", "description": "max matching lines (default 40, max 200)"},
                    }),
                    &["pattern"],
                ),
            },
            ToolSpec {
                name: "find_files".into(),
                description: "List tracked files at the PR head matching a glob (e.g. **/*handler*.go). Max 200 results.".into(),
                parameters: obj_schema(
                    json!({
                        "glob": {"type": "string"},
                    }),
                    &["glob"],
                ),
            },
            ToolSpec {
                name: "vera_search".into(),
                description: "Semantic/keyword search over the indexed repository.".into(),
                parameters: obj_schema(
                    json!({
                        "query": {"type": "string"},
                        "intent": {"type": "string"},
                        "path_glob": {"type": "string"},
                        "lang": {"type": "string"},
                        "limit": {"type": "integer"},
                    }),
                    &["query"],
                ),
            },
            ToolSpec {
                name: "vera_references".into(),
                description:
                    "Find callers (default) or callees of a symbol via the Vera call graph.".into(),
                parameters: obj_schema(
                    json!({
                        "symbol": {"type": "string"},
                        "direction": {"type": "string", "enum": ["callers","callees"]},
                        "limit": {"type": "integer"},
                    }),
                    &["symbol"],
                ),
            },
            ToolSpec {
                name: "vera_grep".into(),
                description: "Regex search over indexed files.".into(),
                parameters: obj_schema(
                    json!({
                        "pattern": {"type": "string"},
                        "path_glob": {"type": "string"},
                        "limit": {"type": "integer"},
                    }),
                    &["pattern"],
                ),
            },
            ToolSpec {
                name: "vera_overview".into(),
                description: "High-level architecture summary of the indexed repository.".into(),
                parameters: obj_schema(json!({}), &[]),
            },
        ];
        if self.hide_vera {
            all.retain(|t| !t.name.starts_with("vera_"));
        }
        if self.web.is_some() {
            all.extend([
                ToolSpec {
                    name: "web_search".into(),
                    description: "Search the public internet, not this repository. Only for a specific unresolved public package/version/API contract; local tools first. Returns untrusted snippets and result IDs.".into(),
                    parameters: obj_schema(json!({"query": {"type":"string", "maxLength":300}}), &["query"]),
                },
                ToolSpec {
                    name: "web_read".into(),
                    description: "Read bounded untrusted evidence for an ID returned by web_search. Verify official source and exact version; no arbitrary URLs.".into(),
                    parameters: obj_schema(json!({"result_id":{"type":"string", "pattern":"^r[1-9][0-9]*$"}}), &["result_id"]),
                },
            ]);
        }
        if !self.skills.is_empty() {
            all.push(ToolSpec {
                name: "read_skill".into(),
                description: "Read a listed project skill or a relative file inside it, from the immutable base commit (not the PR head).".into(),
                parameters: obj_schema(json!({"name": {"type": "string"}, "file": {"type": "string"}}), &["name"]),
            });
        }
        match &self.allowed {
            Some(names) => all
                .into_iter()
                .filter(|t| names.contains(&t.name))
                .collect(),
            None => all,
        }
    }

    fn truncate(&self, s: String) -> String {
        crate::text::truncate_bytes(&s, self.max_output_bytes)
    }

    fn resolve_path(&self, path: &str) -> Result<PathBuf, String> {
        let p = PathBuf::from(path);
        if p.is_absolute() || path.contains("..") {
            return Err("path must be relative to the repo root".into());
        }
        let joined = self.repo_root.join(&p);
        let canon = joined
            .canonicalize()
            .map_err(|e| format!("cannot resolve {path}: {e}"))?;
        if !canon.starts_with(&self.repo_root) {
            return Err("path escapes repo root".into());
        }
        let relative = canon.strip_prefix(&self.repo_root).unwrap();
        let relative = relative.to_string_lossy();
        #[cfg(windows)]
        let relative = relative.replace('\\', "/");
        if self.is_excluded(&relative) {
            return Err("resolved path is excluded by the repository content policy".into());
        }
        Ok(canon)
    }

    async fn read_file(&self, args: &Value) -> Result<String, String> {
        let path = args["path"].as_str().ok_or("missing path")?;
        let path = path.trim_start_matches("./");
        if self.is_excluded(path) {
            return Err(format!(
                "{path} is excluded by the repository content policy"
            ));
        }
        let text = match &self.head {
            Some(head) => {
                if path.is_empty() || path.starts_with('/') || path.split('/').any(|c| c == "..") {
                    return Err("path must be relative to the repo root".into());
                }
                let bytes = crate::git::read_blob(&self.repo_root, head, path, MAX_READ_BYTES)
                    .await
                    .map_err(|e| format!("read {path}: {e}"))?
                    .ok_or_else(|| {
                        format!("{path} is not a tracked regular file at the reviewed head")
                    })?;
                String::from_utf8(bytes).map_err(|_| format!("{path} is not UTF-8 text"))?
            }
            None => {
                let canon = self.resolve_path(path)?;
                let meta = canon.metadata().map_err(|e| format!("read {path}: {e}"))?;
                if !meta.is_file() || meta.len() > MAX_READ_BYTES as u64 {
                    return Err("expected a regular file up to 4 MiB".into());
                }
                std::fs::read_to_string(&canon).map_err(|e| format!("read {path}: {e}"))?
            }
        };
        self.stats
            .lock()
            .unwrap()
            .files_read
            .insert(path.to_string());
        let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
        let end = args["end_line"].as_u64().map(|e| e as usize);
        let mut out = String::new();
        for (i, l) in text.lines().enumerate().skip(start - 1) {
            let ln = i + 1;
            if let Some(e) = end
                && ln > e
            {
                break;
            }
            if ln - start >= 400 {
                out.push_str("...[max 400 lines per call]\n");
                break;
            }
            out.push_str(&format!("{}| {}\n", ln, l));
        }
        Ok(out)
    }

    /// Git, Revera and Vera working directories (Vera 2 builds into
    /// `.vera.build`, swaps through `.vera.old` and keeps failed-index
    /// checkpoints in `.vera.resume`).
    fn is_internal_dir(c: &str) -> bool {
        matches!(
            c,
            ".git" | ".vera" | ".vera.build" | ".vera.old" | ".vera.resume" | ".revera"
        )
    }

    fn is_internal_path(p: &str) -> bool {
        p.split('/').any(Self::is_internal_dir)
    }

    async fn grep_repo(&self, args: &Value) -> Result<String, String> {
        let pat = args["pattern"].as_str().ok_or("missing pattern")?;
        if pat.trim().is_empty() {
            return Err("pattern must not be empty".into());
        }
        let limit = args["limit"].as_u64().unwrap_or(40).clamp(1, 200) as usize;
        let (lines, more) = tokio::time::timeout(
            LOCAL_TOOL_TIMEOUT,
            crate::git::grep_at(
                &self.repo_root,
                self.head.as_deref(),
                pat,
                args["path_glob"].as_str(),
                &self.vera.exclude,
                limit,
                |p| !self.is_excluded(p),
            ),
        )
        .await
        .map_err(|_| "grep_repo timed out".to_string())?
        .map_err(|e| e.to_string())?;
        if lines.is_empty() {
            return Ok("no matches".into());
        }
        let mut s = lines.join("\n");
        s.push('\n');
        if more {
            s.push_str("...[more matching lines omitted; narrow the pattern or path_glob]\n");
        }
        Ok(s)
    }

    async fn head_tracked_files(&self) -> Result<Option<&HashSet<String>>, String> {
        let Some(head) = self.head.as_deref() else {
            return Ok(None);
        };
        let tracked = self
            .head_files
            .get_or_try_init(|| async {
                tokio::time::timeout(
                    LOCAL_TOOL_TIMEOUT,
                    crate::git::tracked_files(&self.repo_root, head),
                )
                .await
                .map_err(|_| anyhow::anyhow!("list tracked files at reviewed head timed out"))?
            })
            .await
            .map_err(|e| format!("list tracked files at reviewed head: {e}"))?;
        Ok(Some(tracked))
    }

    async fn find_files(&self, args: &Value) -> Result<String, String> {
        let glob = args["glob"].as_str().ok_or("missing glob")?;
        let mut files: Vec<String> = if let Some(tracked) = self.head_tracked_files().await? {
            let trimmed = glob.trim();
            let matcher = if trimmed.is_empty() || trimmed == "**" {
                None
            } else {
                // Match `git ls-files -- :(glob)<glob>` semantics: `*` stays
                // within one path segment unless `**` is used.
                let g = globset::GlobBuilder::new(trimmed)
                    .literal_separator(true)
                    .build()
                    .map_err(|_| format!("invalid glob {glob:?}"))?;
                Some(g.compile_matcher())
            };
            let mut list: Vec<String> = tracked
                .iter()
                .filter(|f| !self.is_excluded(f))
                .filter(|f| matcher.as_ref().is_none_or(|m| m.is_match(f.as_str())))
                .cloned()
                .collect();
            list.sort();
            list
        } else {
            let raw = tokio::time::timeout(
                LOCAL_TOOL_TIMEOUT,
                crate::git::ls_files(&self.repo_root, Some(glob), &self.vera.exclude),
            )
            .await
            .map_err(|_| "find_files timed out".to_string())?
            .map_err(|e| e.to_string())?;
            raw.into_iter().filter(|f| !self.is_excluded(f)).collect()
        };
        if files.is_empty() {
            return Ok("no files match".into());
        }
        let total = files.len();
        files.truncate(200);
        let mut s: String = files.iter().map(|f| format!("{f}\n")).collect();
        if total > 200 {
            s.push_str(&format!(
                "...[{} more files; narrow the glob]\n",
                total - 200
            ));
        }
        Ok(s)
    }

    async fn render_vera_results(&self, v: Value) -> Result<String, String> {
        let tracked = self.head_tracked_files().await?;
        let (items, omitted) = filter_search(&v, tracked, |path| self.is_excluded(path))?;
        let mut output = render_search(&items);
        if omitted > 0 {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            if self.head.is_some() {
                output.push_str(&format!(
                    "[{omitted} result(s) outside the reviewed head or excluded by content policy omitted]\n"
                ));
            } else {
                output.push_str(&format!(
                    "[{omitted} result(s) excluded by content policy omitted]\n"
                ));
            }
        }
        Ok(output)
    }

    async fn call_inner(&self, name: &str, args: &Value) -> Result<String, String> {
        match name {
            "read_skill" => self.read_skill(args).await,
            "web_search" => {
                let web = self
                    .web
                    .as_ref()
                    .ok_or("web tools are disabled or unavailable for this repository")?;
                web.search(
                    args["query"].as_str().ok_or("missing query")?,
                    self.web_validation,
                )
                .await
                .map_err(|e| e.to_string())
            }
            "web_read" => {
                let web = self
                    .web
                    .as_ref()
                    .ok_or("web tools are disabled or unavailable for this repository")?;
                web.read(
                    args["result_id"].as_str().ok_or("missing result_id")?,
                    self.web_validation,
                )
                .await
                .map_err(|e| e.to_string())
            }
            "read_file" => self.read_file(args).await,
            "grep_repo" => self.grep_repo(args).await,
            "find_files" => self.find_files(args).await,
            "list_changed_files" => {
                let mut s = String::new();
                for f in &self.diff.files {
                    let status = match f.status {
                        crate::diff::FileStatus::Added => "A",
                        crate::diff::FileStatus::Modified => "M",
                        crate::diff::FileStatus::Deleted => "D",
                        crate::diff::FileStatus::Renamed => "R",
                    };
                    let (mut adds, mut dels) = (0u32, 0u32);
                    for h in &f.hunks {
                        for l in &h.lines {
                            match l.kind {
                                crate::diff::DiffLineKind::Add => adds += 1,
                                crate::diff::DiffLineKind::Del => dels += 1,
                                _ => {}
                            }
                        }
                    }
                    s.push_str(&format!("{} {} +{} -{}\n", f.new_path, status, adds, dels));
                }
                Ok(s)
            }
            "diff_context" => {
                let path = args["path"].as_str().ok_or("missing path")?;
                let line = args["line"].as_u64().ok_or("missing line")? as u32;
                self.diff
                    .diff_context_bounded(path, line, self.max_output_bytes)
            }
            "vera_search" => {
                let q = args["query"].as_str().ok_or("missing query")?;
                let limit = args["limit"].as_u64().unwrap_or(8).clamp(1, 20) as u32;
                let v = self
                    .vera
                    .search(
                        q,
                        args["intent"].as_str(),
                        args["path_glob"].as_str(),
                        args["lang"].as_str(),
                        limit,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                self.render_vera_results(v).await
            }
            "vera_references" => {
                let sym = args["symbol"].as_str().ok_or("missing symbol")?;
                let callees = args["direction"].as_str() == Some("callees");
                let limit = args["limit"].as_u64().unwrap_or(20).clamp(1, 200) as u32;
                let v = self
                    .vera
                    .references(sym, callees, limit)
                    .await
                    .map_err(|e| e.to_string())?;
                self.render_vera_results(v).await
            }
            "vera_grep" => {
                let pat = args["pattern"].as_str().ok_or("missing pattern")?;
                let limit = args["limit"].as_u64().unwrap_or(30).clamp(1, 200) as u32;
                let v = self
                    .vera
                    .grep(pat, args["path_glob"].as_str(), limit)
                    .await
                    .map_err(|e| e.to_string())?;
                self.render_vera_results(v).await
            }
            "vera_overview" => {
                let mut v = self.vera.overview().await.map_err(|e| e.to_string())?;
                let tracked = self.head_tracked_files().await?;
                filter_overview(&mut v, tracked, |p| self.is_excluded(p));
                Ok(serde_json::to_string(&v).unwrap_or_default())
            }
            other => Err(format!("unknown tool {other}")),
        }
    }

    /// Errors are returned to the model as a JSON tool result.
    pub async fn call(&self, name: &str, args: Value) -> String {
        let mut record = CallRecord {
            stats: &self.stats,
            name,
            start: Instant::now(),
            error: true,
        };
        let (out, err) = self.call_checked(name, &args).await;
        record.error = err;
        out
    }

    async fn call_checked(&self, name: &str, args: &Value) -> (String, bool) {
        if let Some(names) = &self.allowed
            && !names.iter().any(|n| n == name)
        {
            return (
                json!({"error": format!("tool {name} not available in this step")}).to_string(),
                true,
            );
        }
        if name.starts_with("vera_")
            && let Some(r) = self.vera_disabled.lock().unwrap().clone()
        {
            return (json!({"error": r}).to_string(), true);
        }
        match self.call_inner(name, args).await {
            Ok(s) => {
                let output = self.truncate(crate::redact::text(&s).into_owned());
                // The shared truncator appends a note beyond its excerpt limit.
                // External evidence has a strict final model-visible byte cap.
                let output = if name.starts_with("web_") {
                    crate::text::excerpt_bytes(&output, self.max_output_bytes)
                } else {
                    output
                };
                (output, false)
            }
            Err(e) => (json!({"error": crate::redact::text(&e)}).to_string(), true),
        }
    }

    async fn read_skill(&self, args: &Value) -> Result<String, String> {
        let name = args["name"].as_str().ok_or("missing name")?;
        let skill = self
            .skills
            .iter()
            .find(|s| s.name == name)
            .ok_or("unknown skill")?;
        let file = match args.get("file") {
            None | Some(Value::Null) => "SKILL.md",
            Some(v) => v.as_str().ok_or("file must be a relative path")?,
        };
        if file.is_empty()
            || file.starts_with('/')
            || file.contains('\\')
            || file.split('/').any(|c| matches!(c, ".." | "." | ""))
            || std::path::Path::new(file).is_absolute()
        {
            return Err("file must be relative to the skill directory, without ..".into());
        }
        let dir = skill
            .path
            .strip_suffix("/SKILL.md")
            .ok_or("invalid skill")?;
        let path = format!("{dir}/{file}");
        if crate::guidance::sensitive(&path) || self.is_excluded(&path) {
            return Err("file is excluded by content policy".into());
        }
        let bytes = crate::git::read_blob(
            &self.repo_root,
            self.skill_base.as_deref().ok_or("skills unavailable")?,
            &path,
            64 * 1024,
        )
        .await
        .map_err(|_| "skill file unavailable or exceeds 64 KiB")?
        .ok_or("skill file not found")?;
        let text = String::from_utf8(bytes).map_err(|_| "skill file is not UTF-8")?;
        self.stats
            .lock()
            .unwrap()
            .skills_read
            .insert(name.to_owned());
        Ok(text)
    }
}

type SearchHit<'a> = (&'a str, &'a Value);

/// Render vera JSON results into compact `path:start-end [type name]` blocks.
fn render_search(items: &[SearchHit<'_>]) -> String {
    let mut out = String::new();
    for &(path, it) in items {
        let start = it["start_line"]
            .as_u64()
            .or_else(|| it["line_start"].as_u64())
            .or_else(|| it["line"].as_u64())
            .unwrap_or(0);
        let end = it["end_line"]
            .as_u64()
            .or_else(|| it["line_end"].as_u64())
            .unwrap_or(start);
        let st = it["symbol_type"]
            .as_str()
            .or_else(|| it["kind"].as_str())
            .unwrap_or("");
        let sn = it["symbol_name"]
            .as_str()
            .or_else(|| it["name"].as_str())
            .unwrap_or("");
        let content = it["content"]
            .as_str()
            .or_else(|| it["text"].as_str())
            .or_else(|| it["snippet"].as_str())
            .unwrap_or("");
        out.push_str(&format!("{path}:{start}-{end} [{st} {sn}]\n{content}\n\n"));
    }
    out
}

fn filter_search<'a>(
    v: &'a Value,
    tracked: Option<&HashSet<String>>,
    is_excluded: impl Fn(&str) -> bool,
) -> Result<(Vec<SearchHit<'a>>, usize), String> {
    // Never forward an unknown envelope: its paths haven't passed content policy.
    let items = v
        .as_array()
        .or_else(|| v["results"].as_array())
        .or_else(|| v["matches"].as_array())
        .ok_or("unsupported Vera result format")?;
    let mut kept = Vec::new();
    for item in items {
        let path = item["path"]
            .as_str()
            .or_else(|| item["file_path"].as_str())
            .or_else(|| item["file"].as_str());
        match path {
            Some(path)
                if !is_excluded(path) && tracked.is_none_or(|files| files.contains(path)) =>
            {
                kept.push((path, item))
            }
            None if tracked.is_none() => kept.push(("?", item)),
            _ => {}
        }
    }
    let omitted = items.len() - kept.len();
    Ok((kept, omitted))
}

/// Filter paths inside a `vera overview` JSON response against the content
/// policy and tracked head tree so sensitive or untracked files never leak.
fn filter_overview(
    v: &mut Value,
    tracked: Option<&HashSet<String>>,
    is_excluded: impl Fn(&str) -> bool + Copy,
) {
    let tracked_dirs: HashSet<&str> = tracked
        .map(|files| {
            let mut dirs = HashSet::new();
            for p in files {
                let mut cur = p.as_str();
                while let Some((dir, _)) = cur.rsplit_once('/') {
                    if !dirs.insert(dir) {
                        break;
                    }
                    cur = dir;
                }
            }
            dirs
        })
        .unwrap_or_default();
    filter_overview_inner(v, tracked, &tracked_dirs, false, is_excluded);
}

fn looks_like_overview_path(s: &str) -> bool {
    if s.contains('/') {
        return true;
    }
    if s.starts_with('.') && s.len() > 1 {
        return true;
    }
    if let Some((stem, ext)) = s.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 10
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        && !s.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return true;
    }
    matches!(s, "Makefile" | "Dockerfile" | "LICENSE" | "CHANGELOG")
}

fn is_tracked_path_or_dir(s: &str, files: &HashSet<String>, dirs: &HashSet<&str>) -> bool {
    files.contains(s) || dirs.contains(s)
}

/// Whether string field `key: value` of an overview object names an excluded
/// or untracked path. Label-like fields (language, kind, …) are kept even
/// when their value resembles a filename, e.g. `"language": "Node.js"`.
fn overview_value_is_hidden_path(
    key: &str,
    value: &str,
    tracked: Option<&HashSet<String>>,
    tracked_dirs: &HashSet<&str>,
    is_excluded: impl Fn(&str) -> bool,
) -> bool {
    let path_key = matches!(
        key,
        "path" | "file" | "file_path" | "dir" | "directory" | "largest" | "entry_point"
    );
    let label_key = matches!(
        key,
        "language"
            | "symbol_type"
            | "name"
            | "kind"
            | "type"
            | "label"
            | "title"
            | "description"
            | "index_size_human"
    );
    if label_key && !value.contains('/') && !value.starts_with('.') {
        return false;
    }
    if is_excluded(value) {
        return true;
    }
    tracked.is_some_and(|files| {
        (path_key || looks_like_overview_path(value))
            && !is_tracked_path_or_dir(value.trim_end_matches('/'), files, tracked_dirs)
    })
}

fn filter_overview_inner(
    v: &mut Value,
    tracked: Option<&HashSet<String>>,
    tracked_dirs: &HashSet<&str>,
    path_context: bool,
    is_excluded: impl Fn(&str) -> bool + Copy,
) {
    match v {
        Value::Array(items) => {
            items.retain_mut(|item| {
                if let Some(obj) = item.as_object() {
                    let path = obj
                        .get("path")
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("file_path").and_then(Value::as_str))
                        .or_else(|| obj.get("file").and_then(Value::as_str));
                    if let Some(p) = path
                        && (is_excluded(p) || tracked.is_some_and(|files| !files.contains(p)))
                    {
                        return false;
                    }
                    // Directory entries (e.g. Vera's `top_directories`) must
                    // name a tracked directory prefix or file.
                    let dir = obj
                        .get("directory")
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("dir").and_then(Value::as_str));
                    if let Some(d) = dir
                        && (is_excluded(d)
                            || tracked.is_some_and(|files| {
                                !is_tracked_path_or_dir(
                                    d.trim_end_matches('/'),
                                    files,
                                    tracked_dirs,
                                )
                            }))
                    {
                        return false;
                    }
                } else if let Some(s) = item.as_str()
                    && (is_excluded(s)
                        || tracked.is_some_and(|files| {
                            (path_context || looks_like_overview_path(s))
                                && !is_tracked_path_or_dir(s, files, tracked_dirs)
                        }))
                {
                    return false;
                }
                filter_overview_inner(item, tracked, tracked_dirs, false, is_excluded);
                true
            });
        }
        Value::Object(map) => {
            map.retain(|k, val| {
                if is_excluded(k)
                    || tracked.is_some_and(|files| {
                        (path_context || looks_like_overview_path(k))
                            && !is_tracked_path_or_dir(k, files, tracked_dirs)
                    })
                {
                    return false;
                }
                if let Some(sv) = val.as_str()
                    && overview_value_is_hidden_path(k, sv, tracked, tracked_dirs, is_excluded)
                {
                    return false;
                }
                let child_path_context = matches!(
                    k.as_str(),
                    "files"
                        | "paths"
                        | "directories"
                        | "top_directories"
                        | "entry_points"
                        | "entries"
                        | "top_files"
                        | "sources"
                        | "by_file"
                );
                filter_overview_inner(val, tracked, tracked_dirs, child_path_context, is_excluded);
                true
            });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::DiffSet;
    use crate::vera::VeraClient;
    use serde_json::json;
    use std::path::Path;

    fn run_git(repo: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vera_tools_filter_working_tree_and_excluded_hits() {
        use std::os::unix::fs::PermissionsExt;

        let repo = tempfile::tempdir().unwrap();
        run_git(repo.path(), &["init", "-q"]);
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src/lib.rs"), "tracked\n").unwrap();
        std::fs::write(repo.path().join(".env"), "secret\n").unwrap();
        run_git(repo.path(), &["add", "--", "src/lib.rs", ".env"]);
        run_git(
            repo.path(),
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "base",
            ],
        );
        let head = crate::git::resolve_commit(repo.path(), "HEAD")
            .await
            .unwrap();
        std::fs::write(repo.path().join("working-only.rs"), "untracked\n").unwrap();
        let exe = repo.path().join("fake-vera");
        std::fs::write(
            &exe,
            r#"#!/bin/sh
cat <<'JSON'
{"results":[
  {"path":"src/lib.rs","start_line":1,"content":"tracked result"},
  {"file_path":"working-only.rs","start_line":1,"content":"untracked result"},
  {"file":".env","start_line":1,"content":"excluded result"},
  {"content":"pathless result"}
]}
JSON
"#,
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let vera = VeraClient {
            exe,
            repo_root: repo.path().to_path_buf(),
            env: vec![],
            backend: "local".into(),
            exclude: vec![".env".into()],
            home: repo.path().join(".vera"),
            rerank: None,
            embedding_pairs: vec![],
            index_key: String::new(),
            rerank_fallbacks: Default::default(),
            semantic_fallbacks: Default::default(),
            deadline: None,
        };
        let toolbox = ToolBox::new(
            repo.path().to_path_buf(),
            Arc::new(DiffSet::default()),
            Arc::new(vera),
            10_000,
        )
        .with_head(&head);

        for (name, args) in [
            ("vera_search", json!({"query":"test"})),
            ("vera_references", json!({"symbol":"test"})),
            ("vera_grep", json!({"pattern":"test"})),
        ] {
            let output = toolbox.call(name, args).await;
            assert!(output.contains("src/lib.rs:1-1"), "{output}");
            assert!(output.contains("tracked result"), "{output}");
            assert!(
                output.contains(
                    "[3 result(s) outside the reviewed head or excluded by content policy omitted]"
                ),
                "{output}"
            );
            assert!(!output.contains("working-only.rs"), "{output}");
            assert!(!output.contains(".env"), "{output}");
            assert!(!output.contains("pathless result"), "{output}");
            assert!(!output.contains("excluded result"), "{output}");
        }

        let invalid_head = ToolBox::new(
            repo.path().to_path_buf(),
            Arc::new(DiffSet::default()),
            toolbox.vera.clone(),
            10_000,
        )
        .with_head("not-a-resolved-commit");
        let output = invalid_head
            .call("vera_search", json!({"query":"test"}))
            .await;
        assert!(
            output.contains("list tracked files at reviewed head"),
            "{output}"
        );
        assert!(!output.contains("tracked result"), "{output}");

        let no_head = ToolBox::new(
            repo.path().to_path_buf(),
            Arc::new(DiffSet::default()),
            toolbox.vera.clone(),
            10_000,
        );
        let output = no_head.call("vera_search", json!({"query":"test"})).await;
        assert!(output.contains("src/lib.rs:1-1"), "{output}");
        assert!(output.contains("working-only.rs:1-1"), "{output}");
        assert!(output.contains("pathless result"), "{output}");
        assert!(
            output.contains("[1 result(s) excluded by content policy omitted]"),
            "{output}"
        );
        assert!(!output.contains(".env"), "{output}");
        assert!(!output.contains("excluded result"), "{output}");
    }

    #[test]
    fn vera_working_directories_are_internal() {
        for p in [
            ".vera/index.db",
            ".vera.build/x",
            ".vera.resume/embeddings.db",
            "sub/.revera/state.json",
            ".vera.old/x",
            ".git/config",
        ] {
            assert!(ToolBox::is_internal_path(p), "{p}");
        }
        for p in ["src/vera.rs", ".veral/x", "docs/.vera.md"] {
            assert!(!ToolBox::is_internal_path(p), "{p}");
        }
    }

    #[test]
    fn filter_search_handles_array_and_matches_shapes() {
        let files = HashSet::from(["tracked.rs".to_string()]);
        for value in [
            json!([{"path":"tracked.rs"},{"file":"loose.rs"}]),
            json!({"matches":[{"file_path":"tracked.rs"},{"file":"loose.rs"}]}),
        ] {
            let (filtered, omitted) =
                filter_search(&value, Some(&files), |path| path == ".env").unwrap();
            assert_eq!(omitted, 1);
            assert_eq!(filtered.len(), 1);
            assert_eq!(filtered[0].0, "tracked.rs");
        }
        // Overview filtering must also drop untracked bare filenames and object keys
        // while keeping schema keys and tracked directory prefixes.
        let tracked = HashSet::from(["src/lib.rs".to_string(), "Cargo.toml".to_string()]);
        let mut overview = json!({
            "languages": ["rust"],
            "directories": {"src": 1, "untracked_dir/sub": 2},
            "files": ["src/lib.rs", "Cargo.toml", "untracked.rs", "scratch_file"],
            "by_file": {"src/lib.rs": 10, "untracked.rs": 3},
            "extra": {"src/untracked.rs": 1, "untracked.rs": 2, "count": 4}
        });
        filter_overview(&mut overview, Some(&tracked), |p| p == ".env");
        assert_eq!(overview["languages"], json!(["rust"]));
        assert_eq!(overview["directories"], json!({"src": 1}));
        assert_eq!(overview["files"], json!(["src/lib.rs", "Cargo.toml"]));
        assert_eq!(overview["by_file"], json!({"src/lib.rs": 10}));
        assert_eq!(overview["extra"], json!({"count": 4}));

        // Vera's overview shape: bare directory entries and string path values
        // are filtered, while labels and non-path fields survive.
        let mut overview = json!({
            "file_count": 3,
            "index_size_human": "1.2 MB",
            "languages": [{"language": "Rust", "files": 1}, {"language": "Node.js", "files": 1}],
            "top_directories": [
                {"directory": "src", "files": 1},
                {"directory": "untracked_dir", "files": 2},
                {"directory": "secrets", "files": 1}
            ],
            "directories": ["src", "untracked_dir"],
            "hotspots": [{"file_path": "src/lib.rs", "chunks": 3}, {"file_path": "gone.rs", "chunks": 9}],
            "summary": {
                "largest": ".env",
                "newest": "untracked.rs",
                "home": "src",
                "main": "src/lib.rs",
                "language": "Node.js",
                "note": "plain words",
                "count": 2
            }
        });
        filter_overview(&mut overview, Some(&tracked), |p| {
            p == ".env" || p == "secrets"
        });
        assert_eq!(overview["file_count"], json!(3));
        assert_eq!(overview["index_size_human"], json!("1.2 MB"));
        assert_eq!(
            overview["languages"],
            json!([{"language": "Rust", "files": 1}, {"language": "Node.js", "files": 1}])
        );
        assert_eq!(
            overview["top_directories"],
            json!([{"directory": "src", "files": 1}])
        );
        assert_eq!(overview["directories"], json!(["src"]));
        assert_eq!(
            overview["hotspots"],
            json!([{"file_path": "src/lib.rs", "chunks": 3}])
        );
        assert_eq!(
            overview["summary"],
            json!({
                "home": "src",
                "main": "src/lib.rs",
                "language": "Node.js",
                "note": "plain words",
                "count": 2
            })
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn content_policy_covers_resolved_files_and_unknown_vera_envelopes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join(".env"), "private").unwrap();
        std::os::unix::fs::symlink(".env", root.join("alias")).unwrap();
        let mut vera = VeraClient::disabled(&root);
        vera.exclude = vec![".env".into()];
        let tools = ToolBox::new(root, Arc::new(DiffSet::default()), Arc::new(vera), 1024);
        let err = tools.read_file(&json!({"path":"alias"})).await.unwrap_err();
        assert!(err.contains("excluded"));
        let err = tools
            .render_vera_results(json!({"hits":[{"file":".env","content":"private"}]}))
            .await
            .unwrap_err();
        assert_eq!(err, "unsupported Vera result format");
    }
}
