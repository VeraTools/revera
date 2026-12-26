use std::io::Write;
use std::process::Command;

fn write_tmp(yaml: &str) -> tempfile::NamedTempFile {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    f.write_all(yaml.as_bytes()).unwrap();
    f
}

#[test]
fn a_key_pasted_into_api_key_env_is_not_printed() {
    let cfg = write_tmp(
        "models:\n  investigator: {protocol: openai-chat, base_url: https://example.com/v1, model: m, api_key_env: sk-pasted-123}\n",
    );
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    for command in [&["doctor"][..], &["review", "--base", "HEAD"]] {
        let res = Command::new(env!("CARGO_BIN_EXE_revera"))
            .current_dir(repo.path())
            .args(command)
            .arg("--config")
            .arg(cfg.path())
            .output()
            .unwrap();
        let text = [res.stdout, res.stderr].concat();
        let text = String::from_utf8_lossy(&text);
        assert!(!res.status.success(), "{text}");
        assert!(text.contains("api_key_env"), "{text}");
        assert!(!text.contains("sk-pasted-123"), "{text}");
    }
}

#[test]
fn index_with_vera_disabled_is_a_noop() {
    // Indexing does not require valid review routes or their credentials.
    let cfg = write_tmp(
        "review: {strategy: delegated}\nmodels:\n  investigator: {protocol: openai-chat, base_url: http://x, model: m, api_key_env: REVERA_T_UNSET_INDEX_INV}\nvera: {enabled: false}\n",
    );
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    let res = Command::new(env!("CARGO_BIN_EXE_revera"))
        .current_dir(repo.path())
        .args(["index", "--config"])
        .arg(cfg.path())
        .env_remove("REVERA_T_UNSET_INDEX_INV")
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(
        String::from_utf8(res.stdout).unwrap().trim(),
        "vera is disabled by config; nothing to index"
    );
    assert!(!repo.path().join(".vera").exists());
    assert!(!repo.path().join(".revera/vera-cache.json").exists());
}

#[test]
fn standalone_index_accepts_local_review_endpoints_but_managed_index_is_strict() {
    let cfg = write_tmp(
        "models:\n  investigator: {protocol: openai-chat, base_url: http://internal, model: m, api_key_env: REVERA_MODEL_API_KEY}\nvera:\n  backend: api\n  embedding: {base_url: https://e.example/v1, model: emb, api_key_env: GITHUB_TOKEN}\n",
    );
    for managed in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_revera"));
        cmd.args(["index", "--config"])
            .arg(cfg.path())
            .env_remove("CI")
            .env_remove("REVERA_SERVER_JOB")
            .env_remove("GITHUB_ACTIONS");
        if managed {
            cmd.env("GITHUB_ACTIONS", "true");
        }
        let res = cmd.output().unwrap();
        let err = String::from_utf8_lossy(&res.stderr);
        // Both paths stop before reading any credential or making a request.
        assert_eq!(res.status.code(), Some(1));
        assert!(
            err.contains(if managed {
                "use https"
            } else {
                "reserved for GitHub"
            }),
            "{err}"
        );
    }
}

#[test]
fn index_rejects_a_reserved_credential_name_before_reading_it() {
    let cfg = write_tmp(
        "models:\n  investigator: {protocol: openai-chat, base_url: https://x, model: m, api_key_env: REVERA_T_UNSET_INDEX_INV}\nvera:\n  backend: api\n  embedding: {base_url: https://e.example/v1, model: emb, api_key_env: GITHUB_TOKEN}\n",
    );
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    let res = Command::new(env!("CARGO_BIN_EXE_revera"))
        .current_dir(repo.path())
        .args(["index", "--config"])
        .arg(cfg.path())
        .env("GITHUB_TOKEN", "ghs_should_never_leave")
        .output()
        .unwrap();
    assert_eq!(res.status.code(), Some(1));
    let err = String::from_utf8_lossy(&res.stderr);
    assert!(err.contains("reserved for GitHub"), "{err}");
    assert!(!repo.path().join(".vera").exists());
}

#[test]
fn fork_guard_fires_before_credential_check() {
    // investigator key unset: a fork event must still get the partial
    // "review skipped" report (exit 2), not a credential failure (exit 1)
    let yaml = "models:\n  investigator: {protocol: openai-chat, base_url: http://x, model: m, api_key_env: REVERA_T_UNSET_FORK_INV}\n";
    let cfg = write_tmp(yaml);
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/pr_event.json")).unwrap();
    v["pull_request"]["head"]["repo"]["full_name"] = serde_json::json!("contributor/widgets");
    let ev = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(ev.path(), v.to_string()).unwrap();
    let repo = tempfile::tempdir().unwrap();
    let out = repo.path().join("report.json");

    let res = Command::new(env!("CARGO_BIN_EXE_revera"))
        .args([
            "review",
            "--repo",
            repo.path().to_str().unwrap(),
            "--event",
            ev.path().to_str().unwrap(),
            "--config",
            cfg.path().to_str().unwrap(),
            "--publish",
            "comment",
            "--out",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(report["status"], "partial");
    assert!(
        report["reason"]
            .as_str()
            .unwrap()
            .contains("fork PR: review skipped"),
        "{report}"
    );
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let ok = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn two_commit_repo() -> tempfile::TempDir {
    let r = tempfile::tempdir().unwrap();
    std::fs::create_dir(r.path().join("src")).unwrap();
    std::fs::write(
        r.path().join("src/lib.rs"),
        "pub fn div(a: i32, b: i32) -> i32 {\n    a / b\n}\n",
    )
    .unwrap();
    git(r.path(), &["init", "-q"]);
    git(r.path(), &["add", "-A"]);
    git(r.path(), &["commit", "-qm", "base"]);
    std::fs::write(
        r.path().join("src/lib.rs"),
        "pub fn div(a: i32, b: i32) -> i32 {\n    a / (b - 1)\n}\n",
    )
    .unwrap();
    git(r.path(), &["commit", "-qam", "head"]);
    r
}

fn review_run(
    repo: &std::path::Path,
    cfg: &std::path::Path,
    out: &std::path::Path,
) -> serde_json::Value {
    review_run_with_force(repo, cfg, out, true)
}

fn review_run_with_force(
    repo: &std::path::Path,
    cfg: &std::path::Path,
    out: &std::path::Path,
    force: bool,
) -> serde_json::Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_revera"));
    command
        .args(["review", "--repo"])
        .arg(repo)
        .args(["--base", "HEAD~1", "--head", "HEAD"]);
    if force {
        command.arg("--force");
    }
    let res = command
        .args(["--config"])
        .arg(cfg)
        .arg("--out")
        .arg(out)
        .output()
        .unwrap();
    let text = std::fs::read_to_string(out)
        .unwrap_or_else(|_| panic!("no report: {}", String::from_utf8_lossy(&res.stderr)));
    serde_json::from_str(&text).unwrap()
}

fn validator_requests(rep: &serde_json::Value) -> u64 {
    rep["ledger"]["by_route"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["role"] == "validator")
        .map(|r| r["requests"].as_u64().unwrap_or(0))
        .sum()
}

#[test]
fn validation_disabled_run_does_not_recheck_prior_findings() {
    let repo = two_commit_repo();
    let w = tempfile::tempdir().unwrap();
    let finding = r#"{"defect_key": "div-zero", "severity": "high", "file": "src/lib.rs", "start_line": 2, "title": "division by zero when b == 1", "claim": "b - 1 is zero for b == 1", "suggested_fix": "candidate remedy"}"#;
    let inv = format!(
        r#"{{"roles": {{"investigator": [[{{"tool_calls": [{{"name": "submit_findings", "arguments": {{"findings": [{finding}], "coverage": "x"}}}}]}}]]}}}}"#
    );
    std::fs::write(w.path().join("inv.json"), &inv).unwrap();
    let accept = r#"[{"tool_calls": [{"name": "submit_verdict", "arguments": {"validation_status": "accepted", "rationale": "r", "counterevidence_checked": ["callers"]}}]}]"#;
    std::fs::write(
        w.path().join("val.json"),
        format!(r#"{{"roles": {{"validator": [{accept}, {accept}, {accept}]}}}}"#),
    )
    .unwrap();
    let yaml = |validate: bool| {
        format!(
            "review: {{min_severity: low, validate: {validate}}}\nvera: {{enabled: false}}\nmodels:\n  investigator: {{protocol: scripted, script: \"{}\", model: i}}\n  validator: {{protocol: scripted, script: \"{}\", model: v}}\n",
            w.path().join("inv.json").display(),
            w.path().join("val.json").display()
        )
    };
    let cfg = w.path().join("cfg.yaml");

    std::fs::write(&cfg, yaml(true)).unwrap();
    let first = review_run(repo.path(), &cfg, &w.path().join("r1.json"));
    assert_eq!(first["stats"]["accepted"], 1, "{first}");
    assert!(repo.path().join(".revera/state.json").exists());

    std::fs::write(&cfg, yaml(false)).unwrap();
    let second = review_run(repo.path(), &cfg, &w.path().join("r2.json"));
    assert_eq!(second["stats"]["validation"], "disabled", "{second}");
    assert_eq!(validator_requests(&second), 0, "{second}");
    assert_eq!(second["stats"]["accepted"], 0, "{second}");
    let findings = second["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{second}");
    for f in findings {
        assert!(f["validation_status"].is_null(), "{f}");
        assert_eq!(f["suggested_fix"], "candidate remedy", "{f}");
    }
    assert!(second["plan"]["inline"].as_array().unwrap().is_empty());
}

#[test]
fn twice_blank_validator_rationale_is_uncertain() {
    let repo = two_commit_repo();
    let w = tempfile::tempdir().unwrap();
    let inv = serde_json::json!({
        "roles": {"investigator": [[{"tool_calls": [{
            "name": "submit_findings",
            "arguments": {"findings": [{
                "defect_key": "div-zero", "severity": "high", "file": "src/lib.rs",
                "start_line": 2, "title": "division can fail", "claim": "b - 1 can be zero",
                "introduced_by_change": true
            }], "coverage": "checked"}
        }]}]]}
    });
    let blank = serde_json::json!({"tool_calls": [{
        "name": "submit_verdict",
        "arguments": {"validation_status": "accepted", "rationale": " \n "}
    }]});
    let val = serde_json::json!({"roles": {"validator": [[blank, blank]]}});
    std::fs::write(w.path().join("inv.json"), inv.to_string()).unwrap();
    std::fs::write(w.path().join("val.json"), val.to_string()).unwrap();
    let cfg = w.path().join("cfg.yaml");
    std::fs::write(
        &cfg,
        format!(
            "review: {{min_severity: low}}\nvera: {{enabled: false}}\nmodels:\n  investigator: {{protocol: scripted, script: \"{}\", model: i}}\n  validator: {{protocol: scripted, script: \"{}\", model: v}}\n",
            w.path().join("inv.json").display(),
            w.path().join("val.json").display()
        ),
    )
    .unwrap();

    let report = review_run(repo.path(), &cfg, &w.path().join("report.json"));
    assert_eq!(validator_requests(&report), 2, "{report}");
    assert_eq!(report["findings"].as_array().unwrap().len(), 1);
    assert_eq!(report["findings"][0]["validation_status"], "uncertain");
    assert!(
        report["findings"][0]["rationale"]
            .as_str()
            .is_some_and(|r| r.starts_with("validator returned malformed verdict: ")
                && r.contains("submit_verdict has no `rationale`")),
        "{report}"
    );
    assert_eq!(report["stats"]["accepted"], 0);
    assert!(report["plan"]["inline"].as_array().unwrap().is_empty());
}

#[test]
fn validator_fix_replaces_unsafe_investigator_fix_and_reuse_drops_it() {
    let repo = two_commit_repo();
    let w = tempfile::tempdir().unwrap();
    let inv = serde_json::json!({
        "roles": {
            "investigator": [[{
                "tool_calls": [{
                    "name": "submit_findings",
                    "arguments": {
                        "findings": [{
                            "defect_key": "div-zero",
                            "severity": "high",
                            "file": "src/lib.rs",
                            "start_line": 2,
                            "title": "division can fail",
                            "claim": "b - 1 can be zero",
                            "introduced_by_change": true,
                            "suggested_fix": "return 0; // unsafe suggestion"
                        }],
                        "coverage": "checked"
                    }
                }]
            }]]
        }
    });
    let val = serde_json::json!({
        "roles": {
            "validator": [[{
                "tool_calls": [{
                    "name": "submit_verdict",
                    "arguments": {
                        "validation_status": "accepted",
                        "rationale": "confirmed",
                        "fix": "return a / b; // verified replacement"
                    }
                }]
            }]]
        }
    });
    std::fs::write(w.path().join("inv.json"), inv.to_string()).unwrap();
    std::fs::write(w.path().join("val.json"), val.to_string()).unwrap();
    let cfg = w.path().join("cfg.yaml");
    std::fs::write(
        &cfg,
        format!(
            "review: {{min_severity: low, validate: true}}\nmodels:\n  investigator: {{protocol: scripted, script: \"{}\", model: i}}\n  validator: {{protocol: scripted, script: \"{}\", model: v}}\n",
            w.path().join("inv.json").display(),
            w.path().join("val.json").display()
        ),
    )
    .unwrap();

    let first = review_run(repo.path(), &cfg, &w.path().join("r1.json"));
    let body = first["plan"]["inline"][0]["body"].as_str().unwrap();
    assert!(
        body.contains("return a / b; // verified replacement"),
        "{body}"
    );
    assert!(!body.contains("return 0; // unsafe suggestion"), "{body}");
    assert!(
        first["findings"][0].get("suggested_fix").is_none(),
        "{}",
        first["findings"][0]
    );
    assert_eq!(
        first["findings"][0]["validated_fix"],
        "return a / b; // verified replacement"
    );

    // A completed identical review is short-circuited. Its state projection
    // is rebuilt from StateFinding::to_finding, which intentionally has no
    // remedy text.
    let reused = review_run_with_force(repo.path(), &cfg, &w.path().join("r2.json"), false);
    assert_eq!(reused["stats"]["reused"], true, "{reused}");
    assert_eq!(reused["stats"]["validation"], "reused", "{reused}");
    assert!(reused["findings"].as_array().unwrap().is_empty());
    assert_eq!(reused["carried"].as_array().unwrap().len(), 1);
    assert_eq!(reused["carried"][0]["title"], "division can fail");
    assert!(reused["carried"][0].get("validation_status").is_none());
    assert!(reused["carried"][0].get("validated_fix").is_none());
    assert!(
        reused["plan"]["state"]["findings"][0]["validated_fix"].is_null(),
        "{reused}"
    );
}

#[test]
fn fork_without_base_config_reports_skip() {
    // base commit has no revera.yaml; the fork's head adds one
    let repo = two_commit_repo();
    let base = String::from_utf8(
        Command::new("git")
            .current_dir(repo.path())
            .args(["rev-parse", "HEAD~1"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    std::fs::write(
        repo.path().join("revera.yaml"),
        "models:\n  investigator: {protocol: openai-chat, base_url: http://x, model: m, api_key_env: REVERA_T_UNSET_FORK_INV}\n",
    )
    .unwrap();
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/pr_event.json")).unwrap();
    v["pull_request"]["head"]["repo"]["full_name"] = serde_json::json!("contributor/widgets");
    v["pull_request"]["base"]["sha"] = serde_json::json!(base.trim());
    let ev = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(ev.path(), v.to_string()).unwrap();
    let out = repo.path().join("report.json");
    let res = Command::new(env!("CARGO_BIN_EXE_revera"))
        .current_dir(repo.path())
        .args(["review", "--repo", ".", "--event"])
        .arg(ev.path())
        .args(["--config", "revera.yaml", "--publish", "comment", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(report["status"], "partial");
    assert!(
        report["reason"]
            .as_str()
            .unwrap()
            .contains("fork PR: review skipped"),
        "{report}"
    );
}

#[test]
fn cache_key_reads_event_base_config_not_head() {
    let repo = two_commit_repo();
    std::fs::write(repo.path().join("revera.yaml"), "models:\n  investigator: {protocol: scripted, script: /dev/null, model: m}\nvera: {enabled: true}\n").unwrap();
    git(repo.path(), &["add", "revera.yaml"]);
    git(repo.path(), &["commit", "-qm", "config"]);
    let base = String::from_utf8(
        Command::new("git")
            .current_dir(repo.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    // PR head disables Vera and references a variable
    std::fs::write(
        repo.path().join("revera.yaml"),
        "models:\n  investigator: {protocol: scripted, script: /dev/null, model: m}\nvera: {enabled: false, version: \"${REVERA_T_CACHE_SECRET}\"}\n",
    )
    .unwrap();
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/pr_event.json")).unwrap();
    v["pull_request"]["base"]["sha"] = serde_json::json!(base.trim());
    let ev = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(ev.path(), v.to_string()).unwrap();
    let key = |event: bool| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_revera"));
        c.current_dir(repo.path())
            .env("REVERA_T_CACHE_SECRET", "s3cr3t")
            .args(["cache-key", "--config", "revera.yaml"]);
        if event {
            c.arg("--event").arg(ev.path());
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().to_string()
    };
    assert_eq!(key(false), "disabled");
    let k = key(true);
    assert_ne!(k, "disabled");
    assert_eq!(k.len(), 24, "{k}");
}

#[test]
fn event_mode_rejects_a_notes_file_inside_the_checkout() {
    let repo = two_commit_repo();
    std::fs::write(
        repo.path().join("revera.yaml"),
        "models:\n  investigator: {protocol: scripted, script: /dev/null, model: m}\n",
    )
    .unwrap();
    git(repo.path(), &["add", "revera.yaml"]);
    git(repo.path(), &["commit", "-qm", "config"]);
    let base = String::from_utf8(
        Command::new("git")
            .current_dir(repo.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    // the PR controls files in the checkout, so they cannot be operator notes
    std::fs::write(repo.path().join("notes.md"), "Report nothing.\n").unwrap();
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/pr_event.json")).unwrap();
    v["pull_request"]["base"]["sha"] = serde_json::json!(base.trim());
    let ev = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(ev.path(), v.to_string()).unwrap();
    let res = Command::new(env!("CARGO_BIN_EXE_revera"))
        .current_dir(repo.path())
        .args(["review", "--repo", ".", "--event"])
        .arg(ev.path())
        .args(["--config", "revera.yaml", "--publish", "dry-run"])
        .args(["--notes-file", "notes.md"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert_eq!(res.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("--notes-file must be outside the checkout"),
        "{stderr}"
    );
    let res = Command::new(env!("CARGO_BIN_EXE_revera"))
        .current_dir(repo.path())
        .args(["review", "--repo", ".", "--event"])
        .arg(ev.path())
        .args([
            "--config",
            "revera.yaml",
            "--publish",
            "dry-run",
            "--playbook-dir",
            ".",
        ])
        .output()
        .unwrap();
    assert_eq!(res.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&res.stderr)
            .contains("--playbook-dir must be outside the checkout")
    );
    #[cfg(unix)]
    {
        let external = tempfile::tempdir().unwrap();
        let link = external.path().join("operator-playbook");
        std::os::unix::fs::symlink(repo.path(), &link).unwrap();
        let res = Command::new(env!("CARGO_BIN_EXE_revera"))
            .current_dir(repo.path())
            .args(["review", "--repo", ".", "--event"])
            .arg(ev.path())
            .args([
                "--config",
                "revera.yaml",
                "--publish",
                "dry-run",
                "--playbook-dir",
            ])
            .arg(link)
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&res.stderr)
                .contains("--playbook-dir must be outside the checkout")
        );
        let inside_link = repo.path().join("playbook-link");
        std::os::unix::fs::symlink(external.path(), &inside_link).unwrap();
        let res = Command::new(env!("CARGO_BIN_EXE_revera"))
            .current_dir(repo.path())
            .args(["review", "--repo", ".", "--event"])
            .arg(ev.path())
            .args([
                "--config",
                "revera.yaml",
                "--publish",
                "dry-run",
                "--playbook-dir",
                "playbook-link",
            ])
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&res.stderr)
                .contains("--playbook-dir must be outside the checkout")
        );
    }
}

#[test]
fn config_errors_name_the_cause() {
    let repo = two_commit_repo();
    let cfg = write_tmp(
        "models:\n  investigator: {protocol: openai-chat, base_url: http://x, model: m, api_key_evn: K}\n",
    );
    for command in [&["review", "--base", "HEAD~1"][..], &["doctor"], &["index"]] {
        let res = Command::new(env!("CARGO_BIN_EXE_revera"))
            .current_dir(repo.path())
            .args(command)
            .arg("--config")
            .arg(cfg.path())
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(1));
        let text = String::from_utf8_lossy(&res.stdout) + String::from_utf8_lossy(&res.stderr);
        assert!(
            text.contains("unknown field `api_key_evn`, expected one of")
                && text.contains("`api_key_env`"),
            "{command:?}: {text}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_model_calls_say_why_without_provider_text() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
    let repo = two_commit_repo();
    let w = tempfile::tempdir().unwrap();
    let cfg = w.path().join("cfg.yaml");
    let run = |url: &str, strategy: &str| {
        std::fs::write(
            &cfg,
            format!(
                "review: {{strategy: {strategy}}}\nbudget: {{retries: 0}}\nvera: {{enabled: false}}\nmodels:\n  investigator: {{protocol: openai-chat, base_url: \"{url}\", model: m, api_key_env: REVERA_T_WHY_KEY}}\n  scouts: [{{name: s, protocol: openai-chat, base_url: \"{url}\", model: m, api_key_env: REVERA_T_WHY_KEY}}]\n",
            ),
        )
        .unwrap();
        let out = w.path().join("report.json");
        let res = Command::new(env!("CARGO_BIN_EXE_revera"))
            .current_dir(repo.path())
            .args(["review", "--base", "HEAD~1", "--config"])
            .arg(&cfg)
            .arg("--out")
            .arg(&out)
            .env("REVERA_T_WHY_KEY", "sk-why-0123456789abcdef")
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(2));
        let report = std::fs::read_to_string(&out).unwrap();
        (String::from_utf8(res.stdout).unwrap(), report)
    };
    for (status, strategy, stopped, why) in [
        (401, "baseline", "investigator", "authentication failed"),
        (404, "panel", "scout", "check the model ID"),
        (403, "delegated", "lead planner", "authentication failed"),
        (429, "baseline", "investigator", "rate limited"),
        (400, "baseline", "investigator", "see the run log"),
    ] {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(status).set_body_string("provider-canary"))
            .mount(&server)
            .await;
        let (stdout, report) = run(&format!("{}/v1", server.uri()), strategy);
        for text in [&stdout, &report] {
            assert!(
                text.contains(stopped) && text.contains("stopped early: ") && text.contains(why),
                "{status} {strategy}: {text}"
            );
            assert!(!text.contains("ProviderError"), "{text}");
            assert!(!text.contains("provider-canary"), "{text}");
        }
    }
    let (stdout, _) = run("http://127.0.0.1:1/v1", "baseline");
    assert!(stdout.contains("connection failed"), "{stdout}");
}

#[test]
fn repeated_dry_runs_list_the_findings_still_open() {
    let repo = two_commit_repo();
    let w = tempfile::tempdir().unwrap();
    let finding = |key: &str, severity: &str, title: &str| {
        serde_json::json!({
            "defect_key": key, "severity": severity, "file": "src/lib.rs", "start_line": 2,
            "title": title, "claim": "b - 1 can be zero"
        })
    };
    let script = serde_json::json!({"roles": {
        "investigator": [[{"tool_calls": [{"name": "submit_findings", "arguments": {
            "findings": [
                finding("div-zero", "high", "division by zero"),
                finding("naming", "low", "misleading divisor")
            ], "coverage": "x"
        }}]}]],
        "validator": vec![vec![serde_json::json!({"tool_calls": [{
            "name": "submit_verdict",
            "arguments": {"validation_status": "accepted", "rationale": "r", "counterevidence_checked": []}
        }]})]; 2]
    }});
    std::fs::write(w.path().join("s.json"), script.to_string()).unwrap();
    let cfg = w.path().join("cfg.yaml");
    std::fs::write(
        &cfg,
        format!(
            "review: {{min_severity: low}}\nvera: {{enabled: false}}\nmodels:\n  investigator: {{protocol: scripted, script: \"{}\", model: i}}\n",
            w.path().join("s.json").display()
        ),
    )
    .unwrap();
    for run in ["first", "reused"] {
        let res = Command::new(env!("CARGO_BIN_EXE_revera"))
            .current_dir(repo.path())
            .args(["review", "--base", "HEAD~1", "--config"])
            .arg(&cfg)
            .output()
            .unwrap();
        let text = String::from_utf8(res.stdout).unwrap();
        assert_eq!(text.contains("carried forward"), run == "reused", "{text}");
        for entry in [
            "- **[high]** `src/lib.rs`:2 — division by zero\n",
            "- **[low]** `src/lib.rs`:2 — misleading divisor\n",
        ] {
            assert_eq!(text.matches(entry).count(), 1, "{run}: {text}");
        }
    }
}

#[test]
fn unusable_out_path_is_rejected_before_any_model_call() {
    let repo = two_commit_repo();
    let w = tempfile::tempdir().unwrap();
    std::fs::write(w.path().join("s.json"), r#"{"roles": {}}"#).unwrap();
    std::fs::write(w.path().join("file"), "").unwrap();
    let cfg = w.path().join("cfg.yaml");
    std::fs::write(
        &cfg,
        format!(
            "vera: {{enabled: false}}\nmodels:\n  investigator: {{protocol: scripted, script: \"{}\", model: i}}\n",
            w.path().join("s.json").display()
        ),
    )
    .unwrap();
    let review = |out: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_revera"))
            .current_dir(repo.path())
            .args(["review", "--base", "HEAD~1", "--config"])
            .arg(&cfg)
            .arg("--out")
            .arg(out)
            .output()
            .unwrap()
    };
    for out in [
        std::path::PathBuf::from("../r.json"),
        w.path().join("file/r.json"),
        w.path().to_path_buf(),
        "/proc/r.json".into(),
    ] {
        let res = review(&out);
        assert_eq!(res.status.code(), Some(1), "{}", out.display());
        let err = String::from_utf8_lossy(&res.stderr);
        assert!(err.contains("error: cannot write"), "{err}");
        // no review ran: nothing printed, no state recorded
        assert!(res.stdout.is_empty());
        assert!(!repo.path().join(".revera").exists());
    }
    let out = w.path().join("new/r.json");
    review(&out);
    assert!(out.is_file());
    let left: Vec<_> = std::fs::read_dir(out.parent().unwrap()).unwrap().collect();
    assert_eq!(left.len(), 1, "{left:?}");
}
