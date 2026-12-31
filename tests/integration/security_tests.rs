//! Trust, secret containment, safe writes and git revision handling.

use revera::config::{Config, PublishMode};
use revera::{fsutil, git, redact};
use std::path::Path;

fn sh_git(dir: &Path, args: &[&str]) -> String {
    crate::common::git(dir, args)
}

const BASE_YAML: &str = r#"
review: {strategy: baseline}
models:
  investigator: {protocol: scripted, script: /dev/null, model: m}
  validator: {protocol: scripted, script: /dev/null, model: v}
vera:
  backend: api
  embedding: {base_url: "https://openrouter.ai/api/v1", model: qwen/qwen3-embedding-8b, api_key_env: REVERA_EMBEDDING_API_KEY}
"#;

fn cfg(extra: &str) -> Config {
    Config::parse(&format!("{BASE_YAML}{extra}"), "test").unwrap()
}

// ---------- publication ----------

#[test]
fn validation_disabled_cannot_publish() {
    let c = Config::parse(
        &BASE_YAML.replace("strategy: baseline", "strategy: baseline, validate: false"),
        "t",
    )
    .unwrap();
    assert!(c.check_publication(PublishMode::Comment).is_err());
    assert!(c.check_publication(PublishMode::DryRun).is_ok());
    assert!(cfg("").check_publication(PublishMode::Comment).is_ok());
}

// ---------- cache identity ----------

#[test]
fn index_identity_ignores_reranker_models_and_credentials() {
    let plain = cfg("");
    let rr = cfg(
        "  reranker: {base_url: \"https://openrouter.ai/api/v1\", model: cohere/rerank-4-pro, api_key_env: REVERA_EMBEDDING_API_KEY}\n",
    );
    let other_key = Config::parse(
        &BASE_YAML.replace(
            "api_key_env: REVERA_EMBEDDING_API_KEY",
            "api_key_env: OTHER_EMBED_KEY",
        ),
        "t",
    )
    .unwrap();
    let other_validator = Config::parse(&BASE_YAML.replace("model: v", "model: v2"), "t").unwrap();
    for c in [&rr, &other_key, &other_validator] {
        assert_eq!(plain.vera.index_key(), c.vera.index_key());
    }
    // but they are part of the review fingerprint
    assert_ne!(
        plain.review_fingerprint("baseline"),
        rr.review_fingerprint("baseline")
    );
    assert_ne!(
        plain.review_fingerprint("baseline"),
        other_validator.review_fingerprint("baseline")
    );
    let text = serde_json::to_string(&rr.review_fingerprint("baseline")).unwrap();
    assert!(!text.contains("REVERA_EMBEDDING_API_KEY"), "{text}");
}

#[test]
fn index_identity_tracks_embedding_model_and_exclusions() {
    let plain = cfg("");
    let other_model = Config::parse(
        &BASE_YAML.replace("qwen3-embedding-8b", "qwen3-embedding-4b"),
        "t",
    )
    .unwrap();
    let excl = cfg("  exclude: [\"vendor/**\"]\n");
    assert_ne!(plain.vera.index_key(), other_model.vera.index_key());
    assert_ne!(plain.vera.index_key(), excl.vera.index_key());
    let ex = plain.vera.effective_excludes();
    assert!(ex.iter().any(|e| e.contains(".env")), "{ex:?}");
}

// ---------- trust ----------

#[test]
fn event_mode_rejects_plain_http_and_reserved_env() {
    let http = Config::parse(
        &BASE_YAML.replace("https://openrouter.ai", "http://evil.example"),
        "t",
    )
    .unwrap();
    assert!(http.check_trust(true).is_err());
    assert!(http.check_trust(false).is_ok());
    let loopback = Config::parse(
        &BASE_YAML.replace("https://openrouter.ai", "http://127.0.0.1:9"),
        "t",
    )
    .unwrap();
    assert!(loopback.check_trust(true).is_ok());
    let gh = Config::parse(
        &BASE_YAML.replace(
            "api_key_env: REVERA_EMBEDDING_API_KEY",
            "api_key_env: GITHUB_TOKEN",
        ),
        "t",
    )
    .unwrap();
    assert!(gh.check_trust(false).is_err());
    let bad = Config::parse(
        &BASE_YAML.replace(
            "api_key_env: REVERA_EMBEDDING_API_KEY",
            "api_key_env: \"A;B\"",
        ),
        "t",
    )
    .unwrap();
    assert!(bad.check_trust(false).is_err());
}

#[test]
fn reranker_endpoint_path_is_validated() {
    for p in ["rerank", "https://x/rerank", "/../rerank"] {
        let c = cfg(&format!(
            "  reranker: {{base_url: \"https://x.example/v1\", model: r, api_key_env: K_RR, endpoint_path: \"{p}\"}}\n"
        ));
        assert!(c.check_trust(true).is_err(), "{p}");
    }
}

fn with_embedding_extra(extra: &str) -> Config {
    Config::parse(
        &BASE_YAML.replace(
            "api_key_env: REVERA_EMBEDDING_API_KEY}",
            &format!("api_key_env: REVERA_EMBEDDING_API_KEY, {extra}}}"),
        ),
        "t",
    )
    .unwrap()
}

#[test]
fn reranker_budget_settings_are_reranker_only_and_candidates_are_positive() {
    for extra in ["candidates: 20", "max_doc_chars: 0"] {
        let error = with_embedding_extra(extra)
            .check_trust(false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "vera.embedding: protocol/endpoint_path/return_documents/candidates/max_doc_chars apply to vera.reranker only",
            "{extra}"
        );
    }
    let reranker = |extra: &str| {
        format!(
            "  reranker: {{base_url: https://api.example.com/v1, model: r, api_key_env: K_RR, {extra}}}\n"
        )
    };
    assert_eq!(
        cfg(&reranker("candidates: 0"))
            .check_trust(false)
            .unwrap_err()
            .to_string(),
        "vera.reranker.candidates must be a positive integer"
    );
    cfg(&reranker("candidates: 1, max_doc_chars: 0"))
        .check_trust(false)
        .unwrap();
    for extra in [
        "candidates: -1",
        "max_doc_chars: -1",
        "candidates: 4294967296",
        "max_doc_chars: 4294967296",
    ] {
        assert!(Config::parse(&format!("{BASE_YAML}{}", reranker(extra)), "t").is_err());
    }
}

#[test]
fn reranker_budgets_change_review_fingerprint_but_keep_index_identity() {
    let plain =
        cfg("  reranker: {base_url: https://api.example.com/v1, model: r, api_key_env: K_RR}\n");
    let fingerprint = plain.review_fingerprint("baseline");
    let index = plain.vera.index_identity();
    let index_key = plain.vera.index_key();
    let mut explicit_defaults = plain.clone();
    let r = explicit_defaults.vera.reranker.as_mut().unwrap();
    r.candidates = Some(20);
    r.max_doc_chars = Some(2000);
    assert_eq!(
        fingerprint,
        explicit_defaults.review_fingerprint("baseline")
    );
    for field in ["candidates", "max_doc_chars"] {
        let mut changed = plain.clone();
        let r = changed.vera.reranker.as_mut().unwrap();
        match field {
            "candidates" => r.candidates = Some(21),
            _ => r.max_doc_chars = Some(0),
        }
        assert_ne!(
            fingerprint,
            changed.review_fingerprint("baseline"),
            "{field}"
        );
        assert_eq!(index, changed.vera.index_identity(), "{field}");
        assert_eq!(index_key, changed.vera.index_key(), "{field}");
    }
}

#[test]
fn embedding_throughput_settings_parse_and_default() {
    let plain = cfg("");
    let e = plain.vera.embedding.as_ref().unwrap();
    assert_eq!(
        e.embedding_config_pairs(),
        vec![
            ("embedding.max_concurrent_requests", "8".to_string()),
            ("embedding.max_in_flight_inputs", "256".to_string()),
            ("embedding.timeout_secs", "120".to_string()),
        ]
    );
    let tuned = with_embedding_extra(
        "max_concurrent_requests: 4, max_in_flight_inputs: 64, timeout_secs: 300",
    );
    assert!(tuned.check_trust(false).is_ok());
    let e = tuned.vera.embedding.as_ref().unwrap();
    assert_eq!(
        e.embedding_config_pairs(),
        vec![
            ("embedding.max_concurrent_requests", "4".to_string()),
            ("embedding.max_in_flight_inputs", "64".to_string()),
            ("embedding.timeout_secs", "300".to_string()),
        ]
    );
}

#[test]
fn embedding_throughput_settings_are_embedding_only_and_positive() {
    for extra in [
        "max_concurrent_requests: 2",
        "max_in_flight_inputs: 128",
        "timeout_secs: 120",
    ] {
        let c = cfg(&format!(
            "  reranker: {{base_url: \"https://x.example/v1\", model: r, api_key_env: K_RR, {extra}}}\n"
        ));
        let e = c.check_trust(false).unwrap_err().to_string();
        assert!(e.contains("vera.embedding only"), "{extra}: {e}");
    }
    for extra in [
        "max_concurrent_requests: 0",
        "max_in_flight_inputs: 0",
        "timeout_secs: 0",
    ] {
        let e = with_embedding_extra(extra)
            .check_trust(false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("positive integer"), "{extra}: {e}");
    }
    let neg = BASE_YAML.replace(
        "api_key_env: REVERA_EMBEDDING_API_KEY}",
        "api_key_env: REVERA_EMBEDDING_API_KEY, timeout_secs: -1}",
    );
    assert!(Config::parse(&neg, "t").is_err());
    let local = Config::parse(
        &BASE_YAML.replace("backend: api", "backend: local").replace(
            "api_key_env: REVERA_EMBEDDING_API_KEY}",
            "api_key_env: REVERA_EMBEDDING_API_KEY, timeout_secs: 90}",
        ),
        "t",
    )
    .unwrap();
    let e = local.check_trust(false).unwrap_err().to_string();
    assert!(e.contains("vera.backend: api only"), "{e}");
}

#[test]
fn embedding_throughput_settings_keep_index_and_review_identity() {
    let plain = cfg("");
    let tuned = with_embedding_extra(
        "max_concurrent_requests: 4, max_in_flight_inputs: 64, timeout_secs: 300",
    );
    assert_eq!(plain.vera.index_key(), tuned.vera.index_key());
    assert_eq!(
        plain.review_fingerprint("baseline"),
        tuned.review_fingerprint("baseline")
    );
}

#[test]
fn embedding_throughput_pairs_apply_to_api_backend_only() {
    let repo = tempfile::tempdir().unwrap();
    let api = Config::parse(
        &BASE_YAML.replace(
            "api_key_env: REVERA_EMBEDDING_API_KEY}",
            "api_key_env: REVERA_TEST_KEY, timeout_secs: 90}",
        ),
        "t",
    )
    .unwrap();
    let client = revera::vera::VeraClient::from_config(&api.vera, repo.path()).unwrap();
    assert_eq!(
        client.embedding_pairs,
        vec![
            ("embedding.max_concurrent_requests", "8".to_string()),
            ("embedding.max_in_flight_inputs", "256".to_string()),
            ("embedding.timeout_secs", "90".to_string()),
        ]
    );
    let local = Config::parse(&BASE_YAML.replace("backend: api", "backend: local"), "t").unwrap();
    let client = revera::vera::VeraClient::from_config(&local.vera, repo.path()).unwrap();
    assert!(client.embedding_pairs.is_empty());
}

#[tokio::test]
async fn event_config_comes_from_base_not_head() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    sh_git(r, &["init", "-q"]);
    std::fs::write(r.join("revera.yaml"), BASE_YAML).unwrap();
    sh_git(r, &["add", "."]);
    sh_git(r, &["commit", "-qm", "base"]);
    let base = sh_git(r, &["rev-parse", "HEAD"]);
    // PR head redirects the embedding endpoint (and its credential)
    std::fs::write(
        r.join("revera.yaml"),
        BASE_YAML.replace(
            "https://openrouter.ai/api/v1",
            "https://attacker.example/v1",
        ),
    )
    .unwrap();
    sh_git(r, &["commit", "-qam", "head"]);
    let res = revera::cli::load_event_config(r, Some(&r.join("revera.yaml")), None, &base).await;
    let (origin, c) = res.unwrap();
    assert!(origin.to_string().contains(&base), "{origin}");
    let e = c.vera.embedding.unwrap();
    assert_eq!(e.base_url, "https://openrouter.ai/api/v1");
}

// ---------- redaction ----------

#[test]
fn redaction_masks_registered_and_recognizable_secrets() {
    assert_eq!(
        redact::secret_env("REVERA_TEST_SECRET_REDACT").as_deref(),
        Some("zz-secret-value-12345"),
        "REVERA_TEST_SECRET_REDACT comes from .cargo/config.toml: run through cargo test, with it unset in the shell"
    );
    let s = "key=zz-secret-value-12345 gh=ghp_abcdefghijklmnopqrstuvwxyz0123456789 or=sk-or-v1-0123456789abcdef0123456789abcdef";
    let out = redact::text(s);
    assert!(!out.contains("zz-secret-value-12345"), "{out}");
    assert!(!out.contains("ghp_abcdefghijklmnop"), "{out}");
    assert!(!out.contains("sk-or-v1-0123456789"), "{out}");
    let mut v = serde_json::json!({"a": ["x zz-secret-value-12345"], "b": {"c": "fine"}});
    redact::json(&mut v);
    assert_eq!(v["a"][0], format!("x {}", redact::REDACTED));
    assert_eq!(v["b"]["c"], "fine");
    // short values are never registered (would redact ordinary text)
    redact::register("abc");
    assert_eq!(redact::text("abc"), "abc");
}

// ---------- safe writes ----------

#[cfg(unix)]
#[test]
fn repo_writes_refuse_symlinks_and_traversal() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();

    // symlinked .revera directory
    symlink(outside.path(), root.path().join(".revera")).unwrap();
    assert!(fsutil::write_repo_file(root.path(), Path::new(".revera/state.json"), b"{}").is_err());
    assert!(!outside.path().join("state.json").exists());
    std::fs::remove_file(root.path().join(".revera")).unwrap();

    // symlinked target file
    std::fs::create_dir(root.path().join(".revera")).unwrap();
    let victim = outside.path().join("victim");
    std::fs::write(&victim, "keep").unwrap();
    symlink(&victim, root.path().join(".revera/state.json")).unwrap();
    assert!(fsutil::write_repo_file(root.path(), Path::new(".revera/state.json"), b"{}").is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    std::fs::remove_file(root.path().join(".revera/state.json")).unwrap();

    // traversal
    assert!(fsutil::write_repo_file(root.path(), Path::new("../x/state.json"), b"{}").is_err());
    assert!(fsutil::write_output(root.path(), Path::new("../escape.md"), b"x").is_err());

    // atomic replace leaves no temp files behind
    fsutil::write_repo_file(root.path(), Path::new(".revera/state.json"), b"one").unwrap();
    fsutil::write_repo_file(root.path(), Path::new(".revera/state.json"), b"two").unwrap();
    assert_eq!(
        std::fs::read_to_string(root.path().join(".revera/state.json")).unwrap(),
        "two"
    );
    let names: Vec<_> = std::fs::read_dir(root.path().join(".revera"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");

    // absolute output: final symlink component refused
    let link = outside.path().join("out.md");
    symlink(&victim, &link).unwrap();
    assert!(fsutil::write_output(root.path(), &link, b"x").is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");

    // absolute output inside the checkout: symlinked ancestors refused
    symlink(outside.path(), root.path().join("reports")).unwrap();
    let inside = root.path().join("reports/sub/out.md");
    assert!(fsutil::write_output(root.path(), &inside, b"x").is_err());
    assert!(!outside.path().join("sub").exists());
    let ok = root.path().join("real/out.md");
    fsutil::write_output(root.path(), &ok, b"y").unwrap();
    assert_eq!(std::fs::read_to_string(&ok).unwrap(), "y");

    // An external symlink into the checkout followed by a missing tail still
    // gets the in-repo checks: the symlinked `reports` ancestor is refused,
    // and a plain missing tail lands inside the checkout.
    let entry = tempfile::tempdir().unwrap();
    symlink(root.path(), entry.path().join("repo")).unwrap();
    let via_link = entry.path().join("repo/reports/new/out.md");
    assert!(fsutil::write_output(root.path(), &via_link, b"x").is_err());
    assert!(!outside.path().join("new").exists());
    let via_missing = entry.path().join("repo/fresh/deeper/out.md");
    fsutil::write_output(root.path(), &via_missing, b"z").unwrap();
    assert_eq!(
        std::fs::read_to_string(root.path().join("fresh/deeper/out.md")).unwrap(),
        "z"
    );
    // A dangling symlink ancestor is refused rather than created through.
    symlink(
        outside.path().join("missing-dir"),
        entry.path().join("dangling"),
    )
    .unwrap();
    assert!(
        fsutil::write_output(root.path(), &entry.path().join("dangling/out.md"), b"x").is_err()
    );
    assert!(!outside.path().join("missing-dir").exists());
}

// ---------- git ----------

fn two_branch_repo() -> (tempfile::TempDir, String, String, String) {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    sh_git(r, &["init", "-q", "-b", "main"]);
    std::fs::write(r.join("a.txt"), "a\n").unwrap();
    sh_git(r, &["add", "."]);
    sh_git(r, &["commit", "-qm", "root"]);
    let root = sh_git(r, &["rev-parse", "HEAD"]);
    sh_git(r, &["checkout", "-qb", "pr"]);
    std::fs::write(r.join("pr.txt"), "pr change\n").unwrap();
    sh_git(r, &["add", "."]);
    sh_git(r, &["commit", "-qm", "pr"]);
    let head = sh_git(r, &["rev-parse", "HEAD"]);
    sh_git(r, &["checkout", "-q", "main"]);
    std::fs::write(r.join("main-only.txt"), "base moved\n").unwrap();
    sh_git(r, &["add", "."]);
    sh_git(r, &["commit", "-qm", "main moves"]);
    let base = sh_git(r, &["rev-parse", "HEAD"]);
    let _ = root;
    let mb = sh_git(r, &["merge-base", "main", "pr"]);
    (d, base, head, mb)
}

#[tokio::test]
async fn diff_uses_merge_base_and_ignores_textconv() {
    let (d, base, head, mb) = two_branch_repo();
    let r = d.path();
    assert_eq!(git::merge_base(r, &base, &head).await.unwrap(), mb);
    // a repo-configured external diff / textconv must never run
    std::fs::write(r.join(".gitattributes"), "*.txt diff=evil\n").unwrap();
    sh_git(r, &["config", "diff.evil.textconv", "touch PWNED; cat"]);
    sh_git(r, &["config", "diff.external", "touch PWNED2; false"]);
    let diff = git::diff(r, &base, &head).await.unwrap();
    assert!(diff.contains("pr.txt"), "{diff}");
    assert!(
        !diff.contains("main-only.txt"),
        "three-dot diff must exclude base-only changes: {diff}"
    );
    assert!(!r.join("PWNED").exists() && !r.join("PWNED2").exists());
}

#[tokio::test]
async fn revisions_are_validated_object_ids() {
    let (d, _base, head, _) = two_branch_repo();
    let r = d.path();
    assert_eq!(git::resolve_commit(r, "pr").await.unwrap(), head);
    assert!(git::resolve_commit(r, "--output=/tmp/x").await.is_err());
    assert!(git::read_blob(r, "HEAD", "a.txt", 100).await.is_err());
    assert_eq!(
        git::read_blob(r, &head, "a.txt", 100)
            .await
            .unwrap()
            .unwrap(),
        b"a\n"
    );
    assert!(git::read_blob(r, &head, "a.txt", 1).await.is_err());
    assert!(
        git::read_blob(r, &head, "missing", 100)
            .await
            .unwrap()
            .is_none()
    );
    assert!(git::is_oid(&head) && !git::is_oid("HEAD") && !git::is_oid(&head[..39]));
}

#[cfg(unix)]
#[tokio::test]
async fn read_blob_refuses_symlink_entries() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    sh_git(r, &["init", "-q"]);
    std::os::unix::fs::symlink("/etc/passwd", r.join("revera.yaml")).unwrap();
    sh_git(r, &["add", "."]);
    sh_git(r, &["commit", "-qm", "link"]);
    let head = sh_git(r, &["rev-parse", "HEAD"]);
    assert!(
        git::read_blob(r, &head, "revera.yaml", 1 << 20)
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn sensitive_globs_cover_nested_credentials_only() {
    let s = revera::tools::glob_set(revera::config::SENSITIVE_GLOBS);
    for p in [
        ".env",
        "app/.env",
        "app/.env.production",
        "certs/server.pem",
        "k.key",
    ] {
        assert!(s.is_match(p), "{p}");
    }
    for p in ["src/env.rs", "docs/keys.md", "environment.yaml"] {
        assert!(!s.is_match(p), "{p}");
    }
}

#[test]
fn config_expansion_ignores_comments_and_rejects_reserved_or_empty_vars() {
    let yaml = r#"
# ${REVERA_NEVER_SET_IN_COMMENT}
models:
  investigator:
    protocol: openai-chat
    base_url: "https://api.example.com/v1"
    api_key_env: MY_KEY
    model: m
    extra_headers:
      x-custom: "${CUSTOM_VAL}"
"#;
    let cfg = Config::parse_with_env(yaml, "test", &|name| match name {
        "CUSTOM_VAL" => Some("val-with-${LITERAL}".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(
        cfg.models.investigator.extra_headers["x-custom"],
        "val-with-${LITERAL}"
    );
    // Empty referenced env var is rejected.
    assert!(Config::parse_with_env(yaml, "test", &|_| Some(String::new())).is_err());
    // Reserved GitHub token interpolation is rejected, including when
    // `github.token_env` itself is interpolated to a custom env var name.
    let gh_yaml = r#"
models:
  investigator:
    protocol: openai-chat
    base_url: "https://api.example.com/v1"
    api_key_env: MY_KEY
    model: m
    extra_headers:
      x-leak: "${GITHUB_TOKEN}"
"#;
    assert!(Config::parse_with_env(gh_yaml, "test", &|_| Some("ghp_fake".into())).is_err());
    let custom_gh_yaml = r#"
github:
  token_env: "${GH_TOKEN_VAR_NAME}"
models:
  investigator:
    protocol: openai-chat
    base_url: "https://api.example.com/v1"
    api_key_env: MY_KEY
    model: "${CUSTOM_GH_TOKEN}"
"#;
    assert!(
        Config::parse_with_env(custom_gh_yaml, "test", &|name| match name {
            "GH_TOKEN_VAR_NAME" => Some("CUSTOM_GH_TOKEN".into()),
            "CUSTOM_GH_TOKEN" => Some("ghp_custom_secret".into()),
            _ => None,
        })
        .is_err()
    );
    // Case-variant duplicate extra_headers keys are rejected.
    let dup_hdr_yaml = r#"
models:
  investigator:
    protocol: openai-chat
    base_url: "https://api.example.com/v1"
    api_key_env: MY_KEY
    model: m
    extra_headers:
      X-Api-Key: first
      x-api-key: second
"#;
    assert!(Config::parse_with_env(dup_hdr_yaml, "test", &|_| None).is_err());
    // Literal config loading preserves `${...}` placeholders without re-expanding.
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("literal.json");
    std::fs::write(
        &cfg_path,
        serde_json::json!({
            "models": {
                "investigator": {
                    "protocol": "openai-chat",
                    "base_url": "https://api.example.com/v1",
                    "api_key_env": "MY_KEY",
                    "model": "m",
                    "extra_headers": {"x-custom": "val-with-${NEVER_EXPANDED}"}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let literal = Config::load_literal(&cfg_path).unwrap();
    assert_eq!(
        literal.models.investigator.extra_headers["x-custom"],
        "val-with-${NEVER_EXPANDED}"
    );
    // Ordinary non-interpolated header values are not registered as global secrets.
    let ordinary_yaml = r#"
models:
  investigator:
    protocol: openai-chat
    base_url: "https://api.example.com/v1"
    api_key_env: MY_KEY
    model: m
    extra_headers:
      Content-Type: "application/json"
      X-Tenant-Note: "nonsecret-ordinary-header-value"
      X-Auth-Token: "hardcoded-sensitive-header-token-123"
      X-Custom-Interpolated: "${INTERPOLATED_HDR_SECRET}"
"#;
    let ordinary = Config::parse_with_env(ordinary_yaml, "test", &|name| match name {
        "INTERPOLATED_HDR_SECRET" => Some("interpolated-header-secret-456".into()),
        _ => None,
    })
    .unwrap();
    ordinary.register_extra_header_secrets();
    assert_eq!(
        redact::text("type=application/json note=nonsecret-ordinary-header-value"),
        "type=application/json note=nonsecret-ordinary-header-value"
    );
    assert_eq!(
        redact::text("tok=hardcoded-sensitive-header-token-123"),
        "tok=[REDACTED]"
    );
    assert_eq!(
        redact::text("hdr=interpolated-header-secret-456"),
        "hdr=[REDACTED]"
    );
}

#[test]
fn reranker_endpoint_path_rejects_protocol_relative_and_query() {
    for p in [
        "//evil.example/rerank",
        "/rerank?x=1",
        "/rerank#frag",
        r"/a\b",
    ] {
        // Single-quoted YAML scalar ensures `\b` is parsed as a literal backslash + `b`,
        // not a YAML backspace control escape.
        let yaml = format!(
            "models:\n  investigator: {{protocol: scripted, script: /tmp/s, model: m}}\nvera:\n  enabled: true\n  backend: api\n  embedding: {{base_url: \"https://x.example/v1\", model: e, api_key_env: K_EMB}}\n  reranker: {{base_url: \"https://x.example/v1\", model: r, api_key_env: K_RR, endpoint_path: '{p}'}}\n"
        );
        let c = Config::parse(&yaml, "test").unwrap();
        assert_eq!(
            c.vera.reranker.as_ref().unwrap().endpoint_path.as_deref(),
            Some(p)
        );
        assert!(c.check_trust(true).is_err(), "{p}");
    }
}

// ---------- suggestions ----------

#[test]
fn checked_suggestion_rejects_every_unsafe_control_range() {
    use revera::findings::{Finding, Suggestion, checked_suggestion};
    let f: Finding = serde_json::from_value(serde_json::json!({
        "defect_key": "guard", "severity": "high", "file": "f.rs", "start_line": 2,
        "title": "Missing guard", "claim": "The changed path accepts invalid input.",
        "trigger": "An empty request", "impact": "A panic",
        "supporting_evidence": [{"path": "f.rs", "start_line": 2, "end_line": 2, "note": "Missing branch"}],
        "validation_status": "accepted", "validated_fix": "Add a guard", "suggested_fix": "Add a guard"
    }))
    .unwrap();
    let diff = revera::diff::parse_unified(
        "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,3 +1,3 @@\n ctx\n-old\n+new\n tail\n",
    );
    let head = "ctx\nnew\ntail\n";
    let with = |replacement: String| Suggestion {
        start_line: 2,
        end_line: 2,
        original: "new\n".into(),
        replacement,
    };
    // Tabs and newlines remain allowed.
    let ok = with("\tfixed\n".into());
    assert_eq!(checked_suggestion(&f, &ok, &diff, head), Some(ok));
    for c in [
        '\u{0}',
        '\u{7}',
        '\u{b}',
        '\u{c}',
        '\r',
        '\u{1b}',
        '\u{7f}',
        '\u{85}',
        '\u{9f}',
        '\u{61c}',
        '\u{200b}',
        '\u{200d}',
        '\u{200e}',
        '\u{200f}',
        '\u{202a}',
        '\u{202e}',
        '\u{2060}',
        '\u{2064}',
        '\u{2066}',
        '\u{2069}',
        '\u{feff}',
        '\u{e0000}',
        '\u{e0041}',
        '\u{e007f}',
    ] {
        let s = with(format!("fix{c}ed\n"));
        assert_eq!(
            checked_suggestion(&f, &s, &diff, head),
            None,
            "U+{:04X} accepted",
            c as u32
        );
    }
    // Neighbours just outside each range are ordinary text.
    for c in ['\u{61b}', '\u{2010}', '\u{2065}', '\u{206a}', '\u{e0080}'] {
        let s = with(format!("fix{c}ed\n"));
        assert!(
            checked_suggestion(&f, &s, &diff, head).is_some(),
            "U+{:04X} rejected",
            c as u32
        );
    }
}

#[tokio::test]
async fn a_pull_request_cannot_hide_its_changes_with_attributes() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    sh_git(r, &["init", "-q", "-b", "main"]);
    std::fs::write(r.join(".gitattributes"), "*.gen -diff\n").unwrap();
    for file in ["a.rs", "b.gen", "c.bin"] {
        std::fs::write(r.join(file), "old\n").unwrap();
    }
    std::fs::write(
        r.join(".gitmodules"),
        "[submodule \"s\"]\n\tpath = s\n\turl = ./s\n",
    )
    .unwrap();
    sh_git(r, &["add", "."]);
    let link = |n: &str| format!("160000,{},s", n.repeat(40));
    sh_git(r, &["update-index", "--add", "--cacheinfo", &link("1")]);
    sh_git(r, &["commit", "-qm", "base"]);
    let base = sh_git(r, &["rev-parse", "HEAD"]);
    std::fs::write(r.join(".gitattributes"), "* -diff\n").unwrap();
    std::fs::write(r.join("a.rs"), "planted\n").unwrap();
    std::fs::write(r.join("b.gen"), "generated\n").unwrap();
    std::fs::write(r.join("c.bin"), b"\0planted\n").unwrap();
    std::fs::write(
        r.join(".gitmodules"),
        "[submodule \"s\"]\n\tpath = s\n\turl = ./s\n\tignore = all\n",
    )
    .unwrap();
    sh_git(r, &["add", "."]);
    sh_git(r, &["update-index", "--add", "--cacheinfo", &link("2")]);
    sh_git(r, &["commit", "-qm", "head"]);
    let head = sh_git(r, &["rev-parse", "HEAD"]);

    let diff = git::diff(r, &base, &head).await.unwrap();
    assert!(
        diff.contains("+planted") && diff.contains("+* -diff"),
        "{diff}"
    );
    assert!(
        diff.contains(&format!("+Subproject commit {}", "2".repeat(40))),
        "{diff}"
    );
    // the base branch may still say what has no useful diff, if git can read it
    let source = format!("--attr-source={base}");
    let reads_base = std::process::Command::new("git")
        .current_dir(r)
        .args([&source, "rev-parse", "HEAD"])
        .output()
        .unwrap()
        .status
        .success();
    assert_eq!(!diff.contains("+generated"), reads_base, "{diff}");
    let (hits, _) = git::grep_at(r, Some(&head), "planted", None, &[], 10, |_| true)
        .await
        .unwrap();
    assert_eq!(hits, ["a.rs:1:planted"]);

    // a review of a subdirectory searches there
    if reads_base {
        std::fs::create_dir(r.join("sub")).unwrap();
        std::fs::write(r.join("sub/d.rs"), "planted\n").unwrap();
        sh_git(r, &["add", "sub"]);
        sh_git(r, &["commit", "-qm", "sub"]);
        let head = sh_git(r, &["rev-parse", "HEAD"]);
        let sub = r.join("sub");
        for glob in [None, Some("*.rs")] {
            let (hits, _) = git::grep_at(&sub, Some(&head), "planted", glob, &[], 10, |_| true)
                .await
                .unwrap();
            assert_eq!(hits, ["d.rs:1:planted"]);
        }
    }
}
