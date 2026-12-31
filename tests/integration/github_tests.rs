use revera::findings::{Finding, Severity, ValidationStatus};
use revera::github::api::GitHubApi;
use revera::github::event::{PrEvent, parse as parse_event};
use revera::github::publish::{decode_state, encode_state, publish};
use revera::report::{InlineComment, LedgerReport, PublicationPlan, RunReport, RunStatus};
use revera::state::{FindingState, ReviewState};
use serde_json::json;
use std::path::Path;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn event() -> PrEvent {
    parse_event(Path::new("tests/fixtures/pr_event.json")).unwrap()
}

fn report_with_findings(inline: Vec<InlineComment>, findings: Vec<Finding>) -> RunReport {
    RunReport {
        status: RunStatus::Complete,
        reason: None,
        base: "b".into(),
        head: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        strategy: "baseline".into(),
        findings,
        carried: vec![],
        rechecks: vec![],
        plan: PublicationPlan {
            inline,
            summary_markdown: "## Revera review\n\n- finding\n".into(),
            state: ReviewState::default(),
            publish_uncertain: false,
        },
        ledger: LedgerReport {
            requests: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            by_route: vec![],
            fallback_events: vec![],
            unavailable_routes: vec![],
            wall_ms: 1,
        },
        publication: Default::default(),
        coverage_gaps: vec![],
        timing: Default::default(),
        stats: Default::default(),
    }
}

fn report(inline: Vec<InlineComment>) -> RunReport {
    report_with_findings(inline, vec![])
}

fn finding(id_body_file: &str) -> Finding {
    Finding {
        category: String::new(),
        duplicate_of: None,
        defect_key: "k".into(),
        severity: Severity::High,
        file: id_body_file.into(),
        start_line: 3,
        end_line: None,
        title: "t".into(),
        claim: "c".into(),
        trigger: "".into(),
        impact: "".into(),
        introduced_by_change: true,
        supporting_evidence: vec![],
        counterevidence_checked: vec![],
        validation_status: Some(ValidationStatus::Accepted),
        suggested_fix: None,
        validated_fix: None,
        suggestion: None,
        source: "investigator".into(),
        rationale: None,
        sources: vec![],
    }
}

#[test]
fn handoff_and_fix_offer_require_completed_accepted_findings() {
    use revera::handoff::Context;
    let context = Context {
        repo: "acme/widgets",
        pr_url: "https://github.com/acme/widgets/pull/42",
        base: "bbbb",
        head: "aaaa",
        review_url: Some("https://review.example/reviews/1"),
        stale: Some(false),
    };
    for (status, accepted) in [
        (RunStatus::Complete, true),
        (RunStatus::Complete, false),
        (RunStatus::Partial, true),
        (RunStatus::Failed, true),
    ] {
        let mut f = finding("src/x.rs");
        if !accepted {
            f.validation_status = Some(ValidationStatus::Rejected);
        }
        let mut report = report_with_findings(vec![], vec![f]);
        report.status = status;
        revera::report::append_handoff(
            &mut report,
            &context,
            Some("https://review.example/fixes/new?job=1"),
            "revera-test[bot]",
        );
        let eligible = status == RunStatus::Complete && accepted;
        assert_eq!(
            report
                .plan
                .summary_markdown
                .contains("Fix with your coding agent"),
            eligible
        );
        assert_eq!(
            report.plan.summary_markdown.contains("Fix with Revera"),
            eligible
        );
        assert_eq!(
            report.plan.summary_markdown.contains("`@revera-test fix`"),
            eligible
        );
        if eligible {
            let opening = concat!(
                "<details>",
                "<",
                "summary>",
                "Fix with your coding agent",
                "<",
                "/summary>"
            );
            assert!(report.plan.summary_markdown.contains(opening));
            assert!(report.plan.summary_markdown.contains("```text"));
            assert!(
                report
                    .plan
                    .summary_markdown
                    .contains("https://review.example/reviews/1")
            );
            revera::report::mark_incomplete_summary(&mut report);
            assert!(!report.plan.summary_markdown.contains(opening));
            assert!(
                !report
                    .plan
                    .summary_markdown
                    .contains("Fix with your coding agent")
            );
            assert!(!report.plan.summary_markdown.contains("Fix with Revera"));
            assert!(report.plan.summary_markdown.contains("Review incomplete"));
        }
    }
    let mut report = report_with_findings(vec![], vec![finding("src/x.rs")]);
    revera::report::append_handoff(&mut report, &context, None, "bot[bot]");
    assert!(!report.plan.summary_markdown.contains("Fix with Revera"));
    let mut large = finding("src/x.rs");
    large.claim = "x".repeat(4000);
    let mut report = report_with_findings(vec![], vec![large]);
    revera::report::append_handoff(&mut report, &context, None, "bot[bot]");
    assert!(
        report
            .plan
            .summary_markdown
            .contains("Fix with your coding agent")
    );
    assert!(!report.plan.summary_markdown.contains("```text"));
}

#[test]
fn carried_only_summary_keeps_instructions_and_fix_offer_without_new_publication() {
    let f = finding("src/bug.rs");
    let mut state = ReviewState::default();
    state.upsert(&f, FindingState::Open);
    state.mark_posted(&[f.id()]);
    let mut report = report(vec![]);
    report.carried = revera::report::carried_findings(&state, &[]);
    report.plan.summary_markdown = revera::report::summary_markdown(&revera::report::Summary {
        carried_open: report.carried.len(),
        ..Default::default()
    });
    let context = revera::handoff::Context {
        repo: "owner/repo",
        pr_url: "https://github.com/owner/repo/pull/1",
        base: "bbbb",
        head: "aaaa",
        review_url: None,
        stale: Some(false),
    };
    revera::report::append_handoff(
        &mut report,
        &context,
        Some("https://review.example/fixes/new?job=1"),
        "app[bot]",
    );
    let summary = &report.plan.summary_markdown;
    for expected in [
        "no accepted findings, 1 still open from earlier runs",
        "Fix with your coding agent",
        "Want Revera to fix these?",
        "Fix with Revera",
        "Still open from earlier reviews",
        "line numbers may have moved",
        &f.id(),
    ] {
        assert!(summary.contains(expected), "{expected}: {summary}");
    }
    assert!(report.plan.inline.is_empty());
    assert!(revera::report::surfaced_ids(&report).is_empty());
    assert!(!revera::pipeline::anchor::is_publishable(
        &report.carried[0].to_finding()
    ));
    report.status = RunStatus::Partial;
    report.plan.summary_markdown.clear();
    revera::report::append_handoff(
        &mut report,
        &context,
        Some("https://review.example/fixes/new?job=1"),
        "app[bot]",
    );
    assert!(report.plan.summary_markdown.is_empty());
}

#[test]
fn reports_without_carried_field_load_and_empty_carried_is_omitted() {
    let old = serde_json::to_value(report(vec![])).unwrap();
    assert!(old.get("carried").is_none());
    let loaded: RunReport = serde_json::from_value(old).unwrap();
    assert!(loaded.carried.is_empty());
}

#[tokio::test]
async fn managed_summary_preserves_server_fix_status_verbatim_before_state() {
    let server = MockServer::start().await;
    mount_no_review_comments(&server).await;
    let block = "<!-- revera:fix-status -->\n**Fix ready** [Preview](https://review.example/fixes/1)\n<!-- /revera:fix-status -->";
    let mut state = ReviewState::default();
    let mut open = finding("src/my_*file.rs");
    open.title = "Use `checked_add`\nnot [x](https://evil) <a href=evil> @someone".into();
    state.upsert(&open, FindingState::Open);
    let mut ticks = finding("src/a`b``c.rs");
    ticks.title = "Preserve the literal path".into();
    state.upsert(&ticks, FindingState::Open);
    let old = format!(
        "<!-- revera-summary -->\nOld summary\n{block}\n{}",
        encode_state(&state)
    );
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"head": {"sha": "a".repeat(40)}, "base": {"ref": "main"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!([{"id": 555, "body": old, "user": {"login": "bot[bot]", "type": "Bot"}}]),
        ))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/555"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 555})))
        .expect(1)
        .mount(&server)
        .await;
    let api = GitHubApi::with_base(&server.uri(), "t");
    let mut report = report(vec![]);
    publish(
        &api,
        &event(),
        &mut report,
        &mut state.clone(),
        10,
        "<!-- revera-summary -->",
        "bot[bot]",
    )
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    let request = requests
        .iter()
        .find(|r| r.method.as_str() == "PATCH")
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    let body = body["body"].as_str().unwrap();
    assert_eq!(revera::github::publish::fix_status_block(body), Some(block));
    assert_eq!(body.matches("<!-- revera:fix-status -->").count(), 1);
    assert!(body.find(block).unwrap() < body.find("<!-- revera-state:").unwrap());
    assert!(body.contains("- `src/my_*file.rs`:3 — Use `checked_add` not \\[x\\](h\u{200b}ttps://evil) &lt;a href=evil> @\u{200b}someone\n"));
    assert!(body.contains("- ```src/a`b``c.rs```:3 — Preserve the literal path\n"));
}

async fn mount_no_review_comments(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(server)
        .await;
}

#[test]
fn parses_pr_event() {
    let e = event();
    assert_eq!(e.repo_full_name, "acme/widgets");
    assert_eq!(e.number, 42);
    assert_eq!(e.head_sha, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    assert_eq!(e.base_sha, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    assert_eq!(e.head_ref, "feat/discount-percent");
    assert_eq!(e.base_ref, "main");
    assert!(!e.is_fork());
    assert_eq!(e.owner_repo(), ("acme", "widgets"));
}

#[test]
fn fork_event_detected() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("fork.json");
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/pr_event.json")).unwrap();
    v["pull_request"]["head"]["repo"]["full_name"] = json!("contributor/widgets");
    std::fs::write(&p, v.to_string()).unwrap();
    let e = parse_event(&p).unwrap();
    assert!(e.is_fork());
    assert_eq!(e.head_repo_full_name, "contributor/widgets");
}

#[test]
fn event_head_repo_and_identity_fields_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("ev.json");
    use serde_json::Value;
    let base: Value = serde_json::from_str(include_str!("../fixtures/pr_event.json")).unwrap();
    let parse_with = |edit: &dyn Fn(&mut Value)| {
        let mut v = base.clone();
        edit(&mut v);
        std::fs::write(&p, v.to_string()).unwrap();
        parse_event(&p)
    };
    // Deleted fork: explicit null head repo parses as a fork.
    let e = parse_with(&|v| v["pull_request"]["head"]["repo"] = json!(null)).unwrap();
    assert!(e.is_fork());
    assert_eq!(e.head_repo_full_name, "");
    // Missing or malformed head repo metadata is not a deleted fork.
    type Edit<'a> = &'a dyn Fn(&mut Value);
    let edits: [Edit; 12] = [
        &|v: &mut Value| {
            v["pull_request"]["head"]
                .as_object_mut()
                .unwrap()
                .remove("repo");
        },
        &|v: &mut Value| v["pull_request"]["head"]["repo"] = json!({}),
        &|v: &mut Value| v["pull_request"]["head"]["repo"]["full_name"] = json!(null),
        &|v: &mut Value| v["pull_request"]["head"]["repo"]["full_name"] = json!(7),
        &|v: &mut Value| v["pull_request"]["head"]["repo"] = json!("acme/widgets"),
        &|v: &mut Value| v["repository"]["full_name"] = json!("acme"),
        &|v: &mut Value| v["repository"]["full_name"] = json!("acme/../widgets"),
        &|v: &mut Value| v["repository"]["full_name"] = json!("acme/wid gets"),
        &|v: &mut Value| v["repository"]["full_name"] = json!("../widgets"),
        &|v: &mut Value| v["number"] = json!(0),
        &|v: &mut Value| v["number"] = json!(-1),
        &|v: &mut Value| v["number"] = json!("42"),
    ];
    for (i, edit) in edits.into_iter().enumerate() {
        assert!(parse_with(edit).is_err(), "case {i}");
    }
}

#[test]
fn unsupported_event_fails() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("ev.json");
    std::fs::write(&p, r#"{"action":"push","ref":"main"}"#).unwrap();
    assert!(parse_event(&p).is_err());
}

#[test]
fn state_blob_roundtrip() {
    let mut s = ReviewState {
        reviewed_base: "b".into(),
        reviewed_head: "h".into(),
        patch_id: "pid".into(),
        ..Default::default()
    };
    s.upsert(&finding("src/x.rs"), FindingState::Open);
    s.mark_posted(&[s.findings[0].id.clone()]);
    let body = format!("## Revera review\n\n...\n{}", encode_state(&s));
    let back = decode_state(&body).unwrap();
    assert_eq!(back.reviewed_head, "h");
    assert_eq!(back.patch_id, "pid");
    assert_eq!(back.findings.len(), 1);
    assert!(back.findings[0].posted);
}

#[tokio::test]
async fn head_moved_refuses() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": "cccccccccccccccccccccccccccccccccccccccc"}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    let api = GitHubApi::with_base(&server.uri(), "t");
    let mut rep = report(vec![]);
    let mut st = ReviewState::default();
    let p = publish(
        &api,
        &event(),
        &mut rep,
        &mut st,
        10,
        "<!-- revera-summary -->",
        "github-actions[bot]",
    )
    .await
    .unwrap();
    assert_eq!(
        p.skipped_reason.as_deref(),
        Some(
            "head moved aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa -> cccccccccccccccccccccccccccccccccccccccc"
        )
    );
    assert!(p.review_id.is_none());
    assert_eq!(rep.status, RunStatus::Partial);
    let pub_phase = rep
        .timing
        .phases
        .iter()
        .find(|p| p.phase == "publish")
        .expect("skipped publish phase recorded");
    assert_eq!(pub_phase.outcome, "skipped");
    assert_eq!(rep.timing.skipped_phases, 1);
    assert_eq!(rep.timing.incomplete_phases, 0);
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "only the head re-check may hit the API");
}

#[tokio::test]
async fn publication_retarget_refuses_but_base_sha_drift_publishes() {
    for live_base in ["release", "main"] {
        let server = MockServer::start().await;
        let ev = event();
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/pulls/42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "head": {"sha": ev.head_sha}, "base": {"ref": live_base, "sha": "c".repeat(40)}
            })))
            .expect(1)
            .mount(&server)
            .await;
        mount_no_review_comments(&server).await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/widgets/issues/42/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/acme/widgets/issues/42/comments"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 100})))
            .expect(if live_base == "main" { 1 } else { 0 })
            .mount(&server)
            .await;
        let api = GitHubApi::with_base(&server.uri(), "t");
        let mut report = report(vec![]);
        let mut state = ReviewState::default();
        let result = publish(
            &api,
            &ev,
            &mut report,
            &mut state,
            10,
            "<!-- revera-summary -->",
            "bot[bot]",
        )
        .await
        .unwrap();
        if live_base == "release" {
            assert_eq!(
                result.skipped_reason.as_deref(),
                Some("base changed main -> release")
            );
            assert_eq!(report.status, RunStatus::Partial);
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        } else {
            assert!(result.skipped_reason.is_none());
            assert_eq!(report.status, RunStatus::Complete);
            assert_eq!(result.summary_comment_id, Some(100));
        }
    }
}

#[tokio::test]
async fn happy_path_posts_review_and_summary() {
    let server = MockServer::start().await;
    mount_no_review_comments(&server).await;
    let head_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": head_sha}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 777})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 555})))
        .mount(&server)
        .await;

    let api = GitHubApi::with_base(&server.uri(), "t");
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    let mut rep = report(vec![InlineComment {
        file: "src/x.rs".into(),
        line: 3,
        end_line: None,
        body,
    }]);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    let p = publish(
        &api,
        &event(),
        &mut rep,
        &mut st,
        10,
        "<!-- revera-summary -->",
        "github-actions[bot]",
    )
    .await
    .unwrap();
    assert_eq!(p.review_id, Some(777));
    assert_eq!(p.summary_comment_id, Some(555));
    assert!(st.findings[0].posted);

    let reqs = server.received_requests().await.unwrap();
    let review_req = reqs
        .iter()
        .find(|r| r.url.path() == "/repos/acme/widgets/pulls/42/reviews")
        .expect("review was posted");
    let v: serde_json::Value = serde_json::from_slice(&review_req.body).unwrap();
    assert_eq!(v["event"], "COMMENT");
    assert_eq!(v["comments"][0]["path"], "src/x.rs");
    assert_eq!(v["comments"][0]["side"], "RIGHT");
    assert!(!v["body"].as_str().unwrap().contains("revera-state"));
    let comment_req = reqs
        .iter()
        .find(|r| r.url.path() == "/repos/acme/widgets/issues/42/comments" && r.method == "POST")
        .expect("summary comment posted");
    let v: serde_json::Value = serde_json::from_slice(&comment_req.body).unwrap();
    let body = v["body"].as_str().unwrap();
    assert!(body.contains("<!-- revera-summary -->"));
    assert!(decode_state(body).is_some());
}

#[tokio::test]
async fn second_run_updates_summary_and_posts_only_unposted() {
    let server = MockServer::start().await;
    mount_no_review_comments(&server).await;
    let head_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    // existing managed comment carrying a state blob where f1 is posted
    let f1 = finding("src/x.rs");
    let mut prev = ReviewState::default();
    prev.upsert(&f1, FindingState::Open);
    prev.mark_posted(&[f1.id()]);
    let existing_body = format!("<!-- revera-summary -->\nold\n{}", encode_state(&prev));
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": head_sha}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 555, "body": existing_body, "user": {"login": "github-actions[bot]", "type": "Bot"}}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/555"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 555})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 778})))
        .mount(&server)
        .await;

    let api = GitHubApi::with_base(&server.uri(), "t");
    // inline plan has the already-posted f1 and a new f2
    let f2 = {
        let mut f = finding("src/y.rs");
        f.defect_key = "k2".into();
        f.start_line = 9;
        f
    };
    let mut rep = report(vec![
        InlineComment {
            file: f1.file.clone(),
            line: f1.start_line,
            end_line: None,
            body: revera::report::finding_body(&f1),
        },
        InlineComment {
            file: f2.file.clone(),
            line: f2.start_line,
            end_line: None,
            body: revera::report::finding_body(&f2),
        },
    ]);
    let mut st = prev.clone();
    st.upsert(&f2, FindingState::Open);
    let p = publish(
        &api,
        &event(),
        &mut rep,
        &mut st,
        10,
        "<!-- revera-summary -->",
        "github-actions[bot]",
    )
    .await
    .unwrap();
    assert_eq!(p.review_id, Some(778));
    assert_eq!(p.summary_comment_id, Some(555));

    let reqs = server.received_requests().await.unwrap();
    let review_req = reqs
        .iter()
        .find(|r| r.url.path() == "/repos/acme/widgets/pulls/42/reviews")
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&review_req.body).unwrap();
    let comments = v["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1, "only the unposted id is commented");
    assert_eq!(comments[0]["path"], "src/y.rs");
    assert!(st.findings.iter().all(|f| f.posted));
}

#[tokio::test]
async fn summary_only_finding_marked_posted() {
    let server = MockServer::start().await;
    mount_no_review_comments(&server).await;
    let head_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": head_sha}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 555})))
        .mount(&server)
        .await;

    let api = GitHubApi::with_base(&server.uri(), "t");
    let f = finding("src/outside.rs");
    let mut rep = report_with_findings(vec![], vec![f.clone()]);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    let p = publish(
        &api,
        &event(),
        &mut rep,
        &mut st,
        10,
        "<!-- revera-summary -->",
        "github-actions[bot]",
    )
    .await
    .unwrap();
    assert!(p.review_id.is_none());
    assert_eq!(p.summary_comment_id, Some(555));
    assert!(st.findings[0].posted);
    assert!(
        !st.findings
            .iter()
            .any(|f| f.status == FindingState::Open && !f.posted)
    );

    let reqs = server.received_requests().await.unwrap();
    assert!(
        !reqs
            .iter()
            .any(|r| r.url.path() == "/repos/acme/widgets/pulls/42/reviews")
    );
    let summary_req = reqs
        .iter()
        .find(|r| r.url.path() == "/repos/acme/widgets/issues/42/comments" && r.method == "POST")
        .expect("summary comment posted");
    let v: serde_json::Value = serde_json::from_slice(&summary_req.body).unwrap();
    let persisted = decode_state(v["body"].as_str().unwrap()).unwrap();
    assert!(persisted.findings[0].posted);
}

#[tokio::test]
async fn summary_failure_leaves_finding_unposted() {
    let server = MockServer::start().await;
    let head_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": head_sha}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let api = GitHubApi::with_base(&server.uri(), "t");
    let f = finding("src/outside.rs");
    let mut rep = report_with_findings(vec![], vec![f.clone()]);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    assert!(
        publish(
            &api,
            &event(),
            &mut rep,
            &mut st,
            10,
            "<!-- revera-summary -->",
            "github-actions[bot]",
        )
        .await
        .is_err()
    );
    assert!(!st.findings[0].posted);
}

/// Inline review posted, then the summary upsert fails before the state blob
/// records it. A retry with a fresh (unrecorded) state must not re-post the
/// inline comment: the comment already on the PR is the durable record.
#[tokio::test]
async fn retry_after_summary_failure_does_not_duplicate_inline() {
    let server = MockServer::start().await;
    let head_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": head_sha}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    // first run: no inline comments yet
    let first = Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .up_to_n_times(1)
        .mount_as_scoped(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 778})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let api = GitHubApi::with_base(&server.uri(), "t");
    let inline = || {
        vec![InlineComment {
            file: f.file.clone(),
            line: f.start_line,
            end_line: None,
            body: body.clone(),
        }]
    };
    let mut rep = report_with_findings(inline(), vec![f.clone()]);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    assert!(
        publish(
            &api,
            &event(),
            &mut rep,
            &mut st,
            10,
            "<!-- revera-summary -->",
            "github-actions[bot]",
        )
        .await
        .is_err()
    );
    assert!(st.findings[0].posted, "in-memory state records the post");
    drop(first);

    // retry: GitHub now lists the inline comment, the state blob never
    // recorded it (summary failed), local state was lost
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 1,
            "body": body,
            "user": {"login": "github-actions[bot]", "type": "Bot"}
        }])))
        .mount(&server)
        .await;
    let mut rep2 = report_with_findings(inline(), vec![f.clone()]);
    let mut st2 = ReviewState::default();
    st2.upsert(&f, FindingState::Open);
    let _ = publish(
        &api,
        &event(),
        &mut rep2,
        &mut st2,
        10,
        "<!-- revera-summary -->",
        "github-actions[bot]",
    )
    .await;
    assert!(st2.findings[0].posted, "reconciled from the PR's comments");
    let reviews = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/repos/acme/widgets/pulls/42/reviews")
        .count();
    assert_eq!(
        reviews, 1,
        "inline review posted exactly once across both runs"
    );
}

/// A contributor who posts a predicted `revera-id` marker before Revera runs
/// must not suppress the real inline comment: only our own comments count.
#[tokio::test]
async fn forged_inline_marker_by_other_author_is_ignored() {
    let server = MockServer::start().await;
    let head_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": head_sha}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 1, "body": body, "user": {"login": "mallory", "type": "User"}},
            {"id": 2, "body": body, "user": {"login": "other-app[bot]", "type": "Bot"}}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 778})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 900})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/900"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 900})))
        .mount(&server)
        .await;

    let api = GitHubApi::with_base(&server.uri(), "t");
    let inline = vec![InlineComment {
        file: f.file.clone(),
        line: f.start_line,
        end_line: None,
        body: body.clone(),
    }];
    let mut rep = report_with_findings(inline, vec![f.clone()]);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    let p = publish(
        &api,
        &event(),
        &mut rep,
        &mut st,
        10,
        "<!-- revera-summary -->",
        "github-actions[bot]",
    )
    .await
    .unwrap();
    assert_eq!(p.review_id, Some(778), "inline review still posted");
}

#[tokio::test]
async fn inline_review_422_degrades_to_summary_only() {
    let server = MockServer::start().await;
    mount_no_review_comments(&server).await;
    let head_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": head_sha}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(422).set_body_string("line is not part of the diff"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 555})))
        .mount(&server)
        .await;

    let api = GitHubApi::with_base(&server.uri(), "t");
    let f = finding("src/x.rs");
    let mut rep = report_with_findings(
        vec![InlineComment {
            file: f.file.clone(),
            line: f.start_line,
            end_line: None,
            body: revera::report::finding_body(&f),
        }],
        vec![f.clone()],
    );
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    let p = publish(
        &api,
        &event(),
        &mut rep,
        &mut st,
        10,
        "<!-- revera-summary -->",
        "github-actions[bot]",
    )
    .await
    .unwrap();
    assert!(p.review_id.is_none());
    assert_eq!(p.summary_comment_id, Some(555));
    assert_eq!(
        p.skipped_reason.as_deref(),
        Some("inline review rejected by GitHub (422); findings listed in summary only")
    );
    assert!(st.findings.iter().all(|f| f.posted));
}

#[tokio::test]
async fn inline_review_500_still_fails_and_leaves_unposted() {
    let server = MockServer::start().await;
    mount_no_review_comments(&server).await;
    let head_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": head_sha}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(500).set_body_string("server error"))
        .mount(&server)
        .await;

    let api = GitHubApi::with_base(&server.uri(), "t");
    let f = finding("src/x.rs");
    let mut rep = report_with_findings(
        vec![InlineComment {
            file: f.file.clone(),
            line: f.start_line,
            end_line: None,
            body: revera::report::finding_body(&f),
        }],
        vec![f.clone()],
    );
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    assert!(
        publish(
            &api,
            &event(),
            &mut rep,
            &mut st,
            10,
            "<!-- revera-summary -->",
            "github-actions[bot]",
        )
        .await
        .is_err()
    );
    assert!(!st.findings[0].posted);
}

async fn mount_head(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}, "base": {"ref": "main"}
        })))
        .mount(server)
        .await;
}

fn inline_report(f: &Finding) -> RunReport {
    report_with_findings(
        vec![InlineComment {
            file: f.file.clone(),
            line: f.start_line,
            end_line: None,
            body: revera::report::finding_body(f),
        }],
        vec![f.clone()],
    )
}

async fn run_publish(
    api: &GitHubApi,
    rep: &mut RunReport,
    st: &mut ReviewState,
) -> anyhow::Result<revera::report::Publication> {
    publish(
        api,
        &event(),
        rep,
        st,
        10,
        "<!-- revera-summary -->",
        "github-actions[bot]",
    )
    .await
}

fn fast_api(server: &MockServer) -> GitHubApi {
    let mut api = GitHubApi::with_base(&server.uri(), "t");
    api.retry = revera::github::api::RetryPolicy {
        attempts: 3,
        deadline: std::time::Duration::from_secs(5),
        max_wait: std::time::Duration::from_millis(50),
    };
    api
}

#[tokio::test]
async fn review_comment_list_failure_fails_closed_without_posting() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
        .mount(&server)
        .await;
    let api = fast_api(&server);
    let f = finding("src/x.rs");
    let mut rep = inline_report(&f);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    assert!(run_publish(&api, &mut rep, &mut st).await.is_err());
    let reqs = server.received_requests().await.unwrap();
    assert!(
        !reqs.iter().any(|r| r.method == "POST"),
        "nothing may be posted"
    );
    assert!(!st.findings[0].posted);
}

#[tokio::test]
async fn malformed_review_comment_list_is_an_error_not_empty_history() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"message": "ok"})))
        .mount(&server)
        .await;
    let api = fast_api(&server);
    let f = finding("src/x.rs");
    let mut rep = inline_report(&f);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    let err = run_publish(&api, &mut rep, &mut st).await.unwrap_err();
    assert!(format!("{err:#}").contains("not an array"), "{err:#}");
    let reqs = server.received_requests().await.unwrap();
    assert!(!reqs.iter().any(|r| r.method == "POST"));
}

#[tokio::test]
async fn unrelated_422_does_not_degrade_to_summary_only() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_no_review_comments(&server).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(
            ResponseTemplate::new(422)
                .set_body_string(r#"{"message":"Validation Failed: body is too long"}"#),
        )
        .mount(&server)
        .await;
    let api = fast_api(&server);
    let f = finding("src/x.rs");
    let mut rep = inline_report(&f);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    assert!(run_publish(&api, &mut rep, &mut st).await.is_err());
    let reqs = server.received_requests().await.unwrap();
    assert!(
        !reqs
            .iter()
            .any(|r| r.method == "POST" && r.url.path().ends_with("/issues/42/comments")),
        "an unrelated 422 must not be reported as an inline-placement fallback"
    );
    assert!(!st.findings[0].posted);
}

#[tokio::test]
async fn review_ack_without_id_is_a_failure() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_no_review_comments(&server).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"state": "COMMENTED"})))
        .mount(&server)
        .await;
    let api = fast_api(&server);
    let f = finding("src/x.rs");
    let mut rep = inline_report(&f);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    assert!(run_publish(&api, &mut rep, &mut st).await.is_err());
    assert!(!st.findings[0].posted);
}

#[tokio::test]
async fn non_json_success_is_a_failure() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_no_review_comments(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_string("<html>proxy</html>"))
        .mount(&server)
        .await;
    let api = fast_api(&server);
    let f = finding("src/outside.rs");
    let mut rep = report_with_findings(vec![], vec![f.clone()]);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    assert!(run_publish(&api, &mut rep, &mut st).await.is_err());
    assert!(!st.findings[0].posted);
}

#[tokio::test]
async fn get_retries_transient_errors_honouring_retry_after() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(502))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_head(&server).await;
    let api = fast_api(&server);
    let sha = api.get_pull("acme", "widgets", 42).await.unwrap();
    assert_eq!(sha, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn retries_are_bounded_and_not_applied_to_4xx() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/43"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let api = fast_api(&server);
    assert!(api.get_pull("acme", "widgets", 42).await.is_err());
    assert!(api.get_pull("acme", "widgets", 43).await.is_err());
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(
        reqs.iter()
            .filter(|r| r.url.path().ends_with("/42"))
            .count(),
        3
    );
    assert_eq!(
        reqs.iter()
            .filter(|r| r.url.path().ends_with("/43"))
            .count(),
        1
    );
}

#[tokio::test]
async fn malformed_head_sha_is_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"head": {"sha": "--upload-pack=x"}})),
        )
        .mount(&server)
        .await;
    let api = fast_api(&server);
    assert!(api.get_pull("acme", "widgets", 42).await.is_err());
}

#[tokio::test]
async fn ambiguous_review_post_is_reconciled_not_replayed() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    // before the POST: nothing posted; after the 502: our comment is there
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 9, "body": body, "user": {"login": "github-actions[bot]", "type": "Bot"}}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 555})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/555"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 555})))
        .mount(&server)
        .await;
    let api = fast_api(&server);
    let mut rep = inline_report(&f);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    let p = run_publish(&api, &mut rep, &mut st).await.unwrap();
    assert_eq!(p.summary_comment_id, Some(555));
    assert!(st.findings[0].posted);
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(
        reqs.iter()
            .filter(|r| r.method == "POST" && r.url.path().ends_with("/reviews"))
            .count(),
        1,
        "an ambiguous review POST is never replayed"
    );
}

#[tokio::test]
async fn ambiguous_summary_post_adopts_existing_comment() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_no_review_comments(&server).await;
    let st0 = ReviewState::default();
    let landed = format!(
        "<!-- revera-summary -->\n## Revera review\n{}",
        encode_state(&st0)
    );
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 601, "body": landed, "user": {"login": "github-actions[bot]", "type": "Bot"}}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/601"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 601})))
        .mount(&server)
        .await;
    let api = fast_api(&server);
    let f = finding("src/outside.rs");
    let mut rep = report_with_findings(vec![], vec![f.clone()]);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    let p = run_publish(&api, &mut rep, &mut st).await.unwrap();
    assert_eq!(p.summary_comment_id, Some(601));
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.iter().filter(|r| r.method == "POST").count(), 1);
}

#[tokio::test]
async fn published_summary_redacts_secrets() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_no_review_comments(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 555})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/555"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 555})))
        .mount(&server)
        .await;
    let api = fast_api(&server);
    let mut f = finding("src/outside.rs");
    let leaked = "ghp_0123456789abcdefghijABCDEFGHIJ012345";
    f.claim = format!("token {leaked} is hardcoded");
    let mut rep = report_with_findings(vec![], vec![f.clone()]);
    rep.plan.summary_markdown = format!("## Revera review\n\n- {leaked}\n");
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    run_publish(&api, &mut rep, &mut st).await.unwrap();
    for r in server.received_requests().await.unwrap() {
        let b = String::from_utf8_lossy(&r.body);
        assert!(
            !b.contains(leaked),
            "secret leaked in {} {}",
            r.method,
            r.url
        );
        if r.method == "POST" || r.method == "PATCH" {
            let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            if let Some(s) = decode_state(v["body"].as_str().unwrap()) {
                assert!(!serde_json::to_string(&s).unwrap().contains(leaked));
            }
        }
    }
}

#[tokio::test]
async fn reopened_finding_is_reposted_inline_despite_older_commit_comment() {
    let server = MockServer::start().await;
    let head_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let old_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": head_sha}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    // Historical inline comment from an earlier commit before the finding was resolved.
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 100,
            "body": body,
            "commit_id": old_sha,
            "user": {"login": "github-actions[bot]"}
        }])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 999})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 555})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/555"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 555})))
        .mount(&server)
        .await;

    let api = fast_api(&server);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    st.mark_posted(&[f.id()]);
    st.mark(&f.id(), FindingState::Resolved);
    assert!(st.upsert(&f, FindingState::Open));
    assert!(!st.has_posted(&f.id()));
    let mut rep = report_with_findings(
        vec![InlineComment {
            file: f.file.clone(),
            line: f.start_line,
            end_line: None,
            body,
        }],
        vec![f],
    );
    rep.head = head_sha.into();
    let mut ev = event();
    ev.head_sha = head_sha.into();
    let pubn = publish(
        &api,
        &ev,
        &mut rep,
        &mut st,
        10,
        "<!-- revera-summary -->",
        "github-actions[bot]",
    )
    .await
    .unwrap();
    assert_eq!(pubn.review_id, Some(999));
}

#[test]
fn fit_summary_comment_stays_within_github_limit_with_many_verbose_open_findings() {
    let mut st = ReviewState::default();
    for i in 0..80 {
        let mut f = finding(&format!("src/mod_{i}.rs"));
        f.defect_key = format!("defect_{i}");
        f.claim = "x".repeat(400);
        f.trigger = "y".repeat(200);
        f.impact = "z".repeat(200);
        st.upsert(&f, FindingState::Open);
    }
    let body = revera::github::publish::fit_summary_comment(
        "<!-- revera-summary -->",
        "## Revera review\n\nSummary body.",
        "",
        None,
        &st.public_projection(false),
    )
    .unwrap();
    assert!(
        body.chars().count() <= 65_000,
        "comment exceeded 65,000 chars: {}",
        body.chars().count()
    );
    let decoded = decode_state(&body).expect("state blob must remain decodable");
    assert_eq!(decoded.findings.len(), 80);
}

#[tokio::test]
async fn reopened_finding_is_reposted_when_commit_id_remapped_to_head() {
    let server = MockServer::start().await;
    let head_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let old_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": head_sha}, "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    // GitHub remapped `commit_id` to head_sha while `original_commit_id` remains old_sha.
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 101,
            "body": body,
            "commit_id": head_sha,
            "original_commit_id": old_sha,
            "user": {"login": "github-actions[bot]"}
        }])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 1000})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 556})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/556"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 556})))
        .mount(&server)
        .await;

    let api = fast_api(&server);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    st.mark_posted(&[f.id()]);
    st.mark(&f.id(), FindingState::Resolved);
    assert!(st.upsert(&f, FindingState::Open));
    let mut rep = report_with_findings(
        vec![InlineComment {
            file: f.file.clone(),
            line: f.start_line,
            end_line: None,
            body,
        }],
        vec![f],
    );
    rep.head = head_sha.into();
    let mut ev = event();
    ev.head_sha = head_sha.into();
    let pubn = publish(
        &api,
        &ev,
        &mut rep,
        &mut st,
        10,
        "<!-- revera-summary -->",
        "github-actions[bot]",
    )
    .await
    .unwrap();
    assert_eq!(pubn.review_id, Some(1000));
}

#[test]
fn a_withdrawn_finding_outlasts_closed_ones_in_a_full_summary() {
    let mut st = ReviewState::default();
    // hashes do not compress, so only dropping entries makes this fit
    let noise = |i: usize| -> String {
        (0..40)
            .map(|n| revera::findings::finding_id(&format!("{i}"), &format!("{n}")))
            .collect()
    };
    let withdrawn = finding("src/withdrawn.rs");
    st.upsert(&withdrawn, FindingState::Open);
    st.withdraw(&withdrawn.id(), "the caller checks", vec![]);
    for i in 0..205 {
        let mut f = finding(&format!("src/{}.rs", noise(i)));
        f.defect_key = noise(i + 10_000);
        st.upsert(&f, FindingState::Open);
        st.mark(&f.id(), FindingState::Resolved);
    }
    let ids: Vec<String> = st.findings.iter().map(|f| f.id.clone()).collect();
    st.mark_posted(&ids);
    let body = revera::github::publish::fit_summary_comment(
        "<!-- revera-summary -->",
        "## Revera review\n",
        "",
        None,
        &st.public_projection(false),
    )
    .unwrap();
    let decoded = decode_state(&body).unwrap();
    assert!(decoded.findings.len() < 206, "nothing had to be dropped");
    let kept = decoded.find(&withdrawn.id()).unwrap();
    assert!(kept.withdrawn.is_some());
    assert_eq!(kept.to_finding().id(), withdrawn.id());
}

#[test]
fn fit_summary_comment_preserves_resolved_tombstone_and_enforces_hard_cap() {
    // 1. Long visible prose must not erase a posted-resolved tombstone.
    let f = finding("src/tombstone.rs");
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    st.mark_posted(&[f.id()]);
    st.mark(&f.id(), FindingState::Resolved);
    let long_summary = "a".repeat(70_000);
    let body = revera::github::publish::fit_summary_comment(
        "<!-- revera-summary -->",
        &long_summary,
        "",
        None,
        &st.public_projection(false),
    )
    .unwrap();
    assert!(
        body.chars().count() <= 65_000,
        "len={}",
        body.chars().count()
    );
    let mut decoded = decode_state(&body).expect("state blob must remain decodable");
    assert!(
        decoded.upsert(&f, FindingState::Open),
        "reintroducing a compacted resolved tombstone must still detect reopen"
    );

    // 2. 200 open findings with long paths/titles + large fix_block still respect 65,000 cap.
    let mut big = ReviewState::default();
    for i in 0..200 {
        let mut item = finding(&format!("src/{}/file_{i}.rs", "deep_dir/".repeat(15)));
        item.defect_key = format!("defect_{i}");
        item.title = format!("title_{i}_{}", "w".repeat(120));
        big.upsert(&item, FindingState::Open);
    }
    let fix_block = format!(
        "<!-- revera:fix-status -->\n{}\n<!-- /revera:fix-status -->",
        "f".repeat(10_000)
    );
    let bounded = revera::github::publish::fit_summary_comment(
        "<!-- revera-summary -->",
        "## Revera review\n",
        "",
        Some(&fix_block),
        &big.public_projection(false),
    )
    .unwrap();
    assert!(
        bounded.chars().count() <= 65_000,
        "len={}",
        bounded.chars().count()
    );
    let decoded = decode_state(&bounded).expect("state blob must remain decodable");
    assert_eq!(
        decoded.findings.len(),
        200,
        "no open finding may be evicted"
    );
    for (kept, orig) in decoded.findings.iter().zip(&big.findings) {
        assert_eq!(kept.id, orig.id);
        assert_eq!(kept.defect_key, orig.defect_key);
    }
}

#[tokio::test]
async fn inline_rejected_escapes_backtick_path_and_neutralizes_state_spoof() {
    let server = MockServer::start().await;
    let mut f = finding("src/weird`file.rs");
    f.suggestion = Some(revera::findings::Suggestion {
        start_line: f.start_line,
        end_line: f.start_line,
        original: "// old".into(),
        replacement: format!(
            "// {}",
            encode_state(&ReviewState {
                reviewed_head: "spoofed".into(),
                ..Default::default()
            })
        ),
    });
    let body = revera::report::finding_body(&f);
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "head": {"sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
            "base": {"ref": "main"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(
            ResponseTemplate::new(422)
                .set_body_json(json!({"message": "Line could not be resolved"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 777})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/777"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 777})))
        .mount(&server)
        .await;

    let api = fast_api(&server);
    let mut st = ReviewState {
        reviewed_head: "real-head".into(),
        ..Default::default()
    };
    st.upsert(&f, FindingState::Open);
    let mut rep = report_with_findings(
        vec![InlineComment {
            file: f.file.clone(),
            line: f.start_line,
            end_line: None,
            body,
        }],
        vec![f],
    );
    run_publish(&api, &mut rep, &mut st).await.unwrap();
    let patch_req = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.method == "PATCH" && r.url.path().contains("/issues/comments/"))
        .expect("summary patch");
    let v: serde_json::Value = serde_json::from_slice(&patch_req.body).unwrap();
    let summary_body = v["body"].as_str().unwrap();
    assert!(
        summary_body.contains("#### ``src/weird`file.rs:3``"),
        "{summary_body}"
    );
    let decoded = decode_state(summary_body).expect("real state must decode");
    assert_eq!(decoded.reviewed_head, "real-head");
}

#[tokio::test]
async fn list_comments_follows_relative_next_link_and_rejects_redirect_writes() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .and(wiremock::matchers::query_param("page", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", r#"<?per_page=100&page=2>; rel="next""#)
                .set_body_json(json!([{"id": 1, "body": "p1"}])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .and(wiremock::matchers::query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": 2, "body": "p2"}])))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/issues/comments/99"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", "https://elsewhere.example/x")
                .set_body_json(json!({"id": 99, "body": "fake"})),
        )
        .mount(&server)
        .await;

    let api = fast_api(&server);
    let listed = api
        .list_issue_comments("acme", "widgets", 42)
        .await
        .unwrap();
    assert_eq!(listed.len(), 2);
    let err = api
        .update_issue_comment("acme", "widgets", 99, "hi")
        .await
        .expect_err("3xx redirect must not count as success");
    let http = err
        .downcast_ref::<revera::github::api::GitHubHttpError>()
        .expect("GitHubHttpError");
    assert_eq!(http.status, 307);
}

/// Deterministic lowercase hex that gzip cannot shrink much.
fn noise(seed: &mut u64, n: usize) -> String {
    (0..n)
        .map(|_| {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            char::from_digit((*seed % 16) as u32, 16).unwrap()
        })
        .collect()
}

fn noisy_state(path_len: usize) -> ReviewState {
    let mut seed = 0x9e37_79b9_7f4a_7c15;
    let mut st = ReviewState::default();
    for i in 0..200 {
        let mut f = finding(&format!("src/{}.rs", noise(&mut seed, path_len)));
        f.defect_key = format!("defect_{i}");
        st.upsert(&f, FindingState::Open);
    }
    st
}

async fn mount_issue_comments(server: &MockServer, comments: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(comments))
        .mount(server)
        .await;
}

async fn mount_summary_writes(server: &MockServer, id: u64) {
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": id})))
        .mount(server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(format!("/repos/acme/widgets/issues/comments/{id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": id})))
        .mount(server)
        .await;
}

async fn last_summary_body(server: &MockServer) -> String {
    let req = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .rev()
        .find(|r| r.method == "PATCH" && r.url.path().contains("/issues/comments/"))
        .expect("summary patch");
    let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    v["body"].as_str().unwrap().to_string()
}

fn owned(id: u64, body: &str) -> serde_json::Value {
    json!({"id": id, "body": body, "user": {"login": "github-actions[bot]", "type": "Bot"}})
}

#[test]
fn oversized_state_keeps_every_open_identity_via_gzip() {
    let st = noisy_state(200);
    let body = revera::github::publish::fit_summary_comment(
        "<!-- revera-summary -->",
        "## Revera review\n",
        "",
        None,
        &st.public_projection(false),
    )
    .unwrap();
    assert!(body.chars().count() <= 65_000);
    let decoded = decode_state(&body).expect("compressed state must decode");
    assert_eq!(decoded.findings.len(), st.findings.len());
    for (kept, orig) in decoded.findings.iter().zip(&st.findings) {
        assert_eq!(kept.id, orig.id);
        assert_eq!(kept.defect_key, orig.defect_key);
        assert_eq!(kept.to_finding().id(), orig.id, "recheck identity survives");
    }
}

#[test]
fn unfittable_state_is_an_error_not_a_silent_eviction() {
    let st = noisy_state(600);
    assert!(
        revera::github::publish::fit_summary_comment(
            "<!-- revera-summary -->",
            "## Revera review\n",
            "",
            None,
            &st.public_projection(false),
        )
        .is_err()
    );
}

#[tokio::test]
async fn unfittable_state_fails_before_overwriting_summary() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    let prior = format!(
        "<!-- revera-summary -->\n## Revera review\n{}",
        encode_state(&ReviewState::default())
    );
    mount_issue_comments(&server, json!([owned(555, &prior)])).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 555})))
        .expect(0)
        .mount(&server)
        .await;
    let api = fast_api(&server);
    let mut rep = report(vec![]);
    let mut st = noisy_state(600);
    let err = run_publish(&api, &mut rep, &mut st).await.unwrap_err();
    assert!(format!("{err:#}").contains("does not fit"), "{err:#}");
}

#[test]
fn truncation_never_leaves_a_fence_or_details_open() {
    let summary = format!(
        "## Revera review\n\n- entry\n\n<details><summary>Fix with your coding agent</summary>\n\n```text\n{}```\n\n</details>\n",
        "instruction line\n".repeat(5_000)
    );
    let body = revera::github::publish::fit_summary_comment(
        "<!-- revera-summary -->",
        &summary,
        "",
        None,
        &ReviewState::default(),
    )
    .unwrap();
    assert!(body.chars().count() <= 65_000);
    assert!(body.contains("- entry\n"));
    assert!(!body.contains("```text"), "cut inside the handoff fence");
    assert!(
        !body.contains("<details>"),
        "cut inside the handoff details"
    );
    assert!(body.contains("_[summary truncated"));
    assert!(decode_state(&body).is_some());
}

#[tokio::test]
async fn summary_only_finding_cut_from_comment_stays_unposted() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_issue_comments(&server, json!([])).await;
    mount_summary_writes(&server, 555).await;
    let api = fast_api(&server);
    let shown = finding("src/shown.rs");
    let cut = finding("src/cut.rs");
    let mut rep = report_with_findings(vec![], vec![shown.clone(), cut.clone()]);
    rep.plan.summary_markdown = format!(
        "## Revera review\n\n- {}\n{}- {}\n",
        revera::report::summary_entry(&shown),
        "filler prose line\n".repeat(4_000),
        revera::report::summary_entry(&cut)
    );
    let mut st = ReviewState::default();
    st.upsert(&shown, FindingState::Open);
    st.upsert(&cut, FindingState::Open);
    run_publish(&api, &mut rep, &mut st).await.unwrap();
    assert!(st.has_posted(&shown.id()));
    assert!(!st.has_posted(&cut.id()), "a cut finding is not delivered");
    let body = last_summary_body(&server).await;
    assert!(body.chars().count() <= 65_000);
    assert!(!decode_state(&body).unwrap().has_posted(&cut.id()));
}

#[tokio::test]
async fn oversized_rejected_block_does_not_starve_later_details() {
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_no_review_comments(&server).await;
    mount_issue_comments(&server, json!([])).await;
    mount_summary_writes(&server, 555).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(422).set_body_string("line is not part of the diff"))
        .mount(&server)
        .await;
    let mut big = finding("src/a.rs");
    big.defect_key = "a".into();
    let mut small = finding("src/b.rs");
    small.defect_key = "b".into();
    let inline = vec![
        InlineComment {
            file: big.file.clone(),
            line: 3,
            end_line: None,
            body: format!("{}\n<!-- revera-id:{} -->", "x".repeat(66_000), big.id()),
        },
        InlineComment {
            file: small.file.clone(),
            line: 3,
            end_line: None,
            body: revera::report::finding_body(&small),
        },
    ];
    let mut rep = report_with_findings(inline, vec![big.clone(), small.clone()]);
    let mut st = ReviewState::default();
    st.upsert(&big, FindingState::Open);
    st.upsert(&small, FindingState::Open);
    let api = fast_api(&server);
    run_publish(&api, &mut rep, &mut st).await.unwrap();
    let body = last_summary_body(&server).await;
    assert!(body.chars().count() <= 65_000);
    assert!(body.contains("#### `src/b.rs:3`"), "later block kept");
    assert!(st.has_posted(&small.id()));
    assert!(!st.has_posted(&big.id()), "omitted detail is not delivered");
}

#[tokio::test]
async fn rejected_inline_details_survive_the_next_summary_update() {
    let first = MockServer::start().await;
    mount_head(&first).await;
    mount_no_review_comments(&first).await;
    mount_issue_comments(&first, json!([])).await;
    mount_summary_writes(&first, 555).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(422).set_body_string("line is not part of the diff"))
        .mount(&first)
        .await;
    let mut f = finding("src/x.rs");
    f.claim = "distinctive claim detail".into();
    let mut rep = inline_report(&f);
    let mut st = ReviewState::default();
    st.upsert(&f, FindingState::Open);
    run_publish(&fast_api(&first), &mut rep, &mut st)
        .await
        .unwrap();
    let published = last_summary_body(&first).await;
    assert!(published.contains("distinctive claim detail"));
    assert!(st.has_posted(&f.id()));

    // next update: the finding is still open but no longer in this run's plan
    let second = MockServer::start().await;
    mount_head(&second).await;
    mount_issue_comments(&second, json!([owned(555, &published)])).await;
    mount_summary_writes(&second, 555).await;
    let mut rep2 = report(vec![]);
    run_publish(&fast_api(&second), &mut rep2, &mut st)
        .await
        .unwrap();
    let updated = last_summary_body(&second).await;
    assert!(updated.contains("#### `src/x.rs:3`"), "{updated}");
    assert!(updated.contains("distinctive claim detail"), "{updated}");
}

/// Publish the summary of a run that resolved `f` (posted earlier as review
/// comment 100 on the current head), returning that summary body.
async fn summary_after_resolution(f: &Finding, body: &str) -> (ReviewState, String) {
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_issue_comments(&server, json!([])).await;
    mount_summary_writes(&server, 555).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 100, "body": body, "commit_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "user": {"login": "github-actions[bot]"}
        }])))
        .mount(&server)
        .await;
    let mut st = ReviewState::default();
    st.upsert(f, FindingState::Open);
    st.mark_posted(&[f.id()]);
    st.mark(&f.id(), FindingState::Resolved);
    let mut rep = report(vec![]);
    run_publish(&fast_api(&server), &mut rep, &mut st)
        .await
        .unwrap();
    let summary = last_summary_body(&server).await;
    (st, summary)
}

async fn republish_reopened(
    f: &Finding,
    body: &str,
    mut st: ReviewState,
    summary: &str,
    review_comments: serde_json::Value,
    expected_reviews: u64,
) -> ReviewState {
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_issue_comments(&server, json!([owned(555, summary)])).await;
    mount_summary_writes(&server, 555).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(review_comments))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 999})))
        .expect(expected_reviews)
        .mount(&server)
        .await;
    assert!(st.upsert(f, FindingState::Open), "reopened");
    let mut rep = report_with_findings(
        vec![InlineComment {
            file: f.file.clone(),
            line: f.start_line,
            end_line: None,
            body: body.to_string(),
        }],
        vec![f.clone()],
    );
    run_publish(&fast_api(&server), &mut rep, &mut st)
        .await
        .unwrap();
    st
}

#[tokio::test]
async fn reopening_on_a_previously_reviewed_head_is_reposted() {
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    let (st, summary) = summary_after_resolution(&f, &body).await;
    // force-pushed back to the head the original comment was made on
    let original = json!([{
        "id": 100, "body": body, "commit_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "user": {"login": "github-actions[bot]"}
    }]);
    let st = republish_reopened(&f, &body, st, &summary, original, 1).await;
    assert!(st.has_posted(&f.id()));
}

#[tokio::test]
async fn reopened_comment_posted_before_a_failed_summary_is_not_duplicated() {
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    let (st, summary) = summary_after_resolution(&f, &body).await;
    // the reopening's review landed as comment 101, then its summary failed
    let both = json!([
        {"id": 100, "body": body, "commit_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         "user": {"login": "github-actions[bot]"}},
        {"id": 101, "body": body, "commit_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         "user": {"login": "github-actions[bot]"}}
    ]);
    let st = republish_reopened(&f, &body, st, &summary, both, 0).await;
    assert!(st.has_posted(&f.id()));
}

// ---------- inline comments of closed findings ----------

/// Publish a run that closed `f`, whose thread is `comments`; returns the
/// PATCH bodies sent to inline comments, by comment id.
async fn closing_edits(
    f: &Finding,
    withdrawn: Option<&str>,
    comments: serde_json::Value,
    patch_status: u16,
) -> Vec<(String, String)> {
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_issue_comments(&server, json!([])).await;
    mount_summary_writes(&server, 555).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(comments))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(wiremock::matchers::path_regex(
            "^/repos/acme/widgets/pulls/comments/[0-9]+$",
        ))
        .respond_with(move |r: &wiremock::Request| {
            let id: u64 = r.url.path().rsplit('/').next().unwrap().parse().unwrap();
            ResponseTemplate::new(patch_status).set_body_json(json!({"id": id}))
        })
        .mount(&server)
        .await;
    let mut st = ReviewState::default();
    st.upsert(f, FindingState::Open);
    st.mark_posted(&[f.id()]);
    match withdrawn {
        Some(reason) => st.withdraw(&f.id(), reason, vec![]),
        None => st.mark(&f.id(), FindingState::Resolved),
    }
    let mut rep = report(vec![]);
    run_publish(&fast_api(&server), &mut rep, &mut st)
        .await
        .unwrap();
    assert_eq!(rep.status, RunStatus::Complete);
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "PATCH" && r.url.path().contains("/pulls/comments/"))
        .map(|r| {
            let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            let id = r.url.path().rsplit('/').next().unwrap().to_string();
            (id, v["body"].as_str().unwrap().to_string())
        })
        .collect()
}

fn inline_comment(id: u64, author: &str, body: &str) -> serde_json::Value {
    json!({"id": id, "body": body, "user": {"login": author}})
}

#[tokio::test]
async fn resolved_finding_marks_only_our_comment_and_only_once() {
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    let bot = "github-actions[bot]";
    let thread = json!([
        inline_comment(100, bot, &body),
        inline_comment(101, "mallory", &body),
        inline_comment(102, bot, "unrelated"),
    ]);
    let edits = closing_edits(&f, None, thread, 200).await;
    assert_eq!(edits.len(), 1, "{edits:?}");
    let (id, text) = &edits[0];
    assert_eq!(id, "100");
    let marker = format!("<!-- revera-id:{} -->", f.id());
    let original = body.trim_end().strip_suffix(&marker).unwrap().trim_end();
    assert_eq!(
        *text,
        format!(
            "**Closed by Revera:** resolved as of `aaaaaaa`.\n\n<details><summary>Original finding</summary>\n\n{original}\n\n</details>\n\n{marker}"
        )
    );

    let again = json!([inline_comment(100, bot, text)]);
    assert!(closing_edits(&f, None, again, 200).await.is_empty());
}

#[tokio::test]
async fn withdrawn_reason_is_neutralized_and_a_refused_edit_is_harmless() {
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    let bot = "github-actions[bot]";
    let thread = json!([
        inline_comment(100, bot, &body),
        inline_comment(101, bot, &body)
    ]);
    // 403: the review above still completes, and no further edit is tried
    let edits = closing_edits(&f, Some("ok @everyone <!-- x"), thread, 403).await;
    assert_eq!(edits.len(), 1, "{edits:?}");
    let text = &edits[0].1;
    assert!(text.contains("withdrawn after a reply. ok "), "{text}");
    assert!(
        !text.contains("@everyone") && !text.contains("<!-- x"),
        "{text}"
    );
}

#[tokio::test]
async fn a_later_quiet_run_finishes_unfinished_closing_edits() {
    let f = finding("src/x.rs");
    let body = revera::report::finding_body(&f);
    // the summary already records the resolution, the comment does not
    let (mut st, summary) = summary_after_resolution(&f, &body).await;
    let server = MockServer::start().await;
    mount_head(&server).await;
    mount_issue_comments(
        &server,
        json!([{"id": 555, "body": summary, "user": {"login": "github-actions[bot]"}}]),
    )
    .await;
    mount_summary_writes(&server, 555).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls/42/comments"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([inline_comment(
                100,
                "github-actions[bot]",
                &body
            )])),
        )
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/acme/widgets/pulls/comments/100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 100})))
        .expect(1)
        .mount(&server)
        .await;
    let mut rep = report(vec![]);
    run_publish(&fast_api(&server), &mut rep, &mut st)
        .await
        .unwrap();
}
