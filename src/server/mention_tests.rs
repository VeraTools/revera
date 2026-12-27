use super::*;
use dashboard::{Mode, Preferences, RepoPreference, Trigger};
use mentions::Command;

fn comment(body: &str) -> Value {
    json!({"action": "created", "installation": {"id": 9}, "repository": repository(),
        "issue": {"number": 7, "pull_request": {"url": "ignored"}},
        "comment": {"id": 33, "body": body, "author_association": "OWNER",
            "user": {"login": "maintainer", "type": "User"}}})
}

#[test]
fn mention_commands_require_boundaries_and_ignore_markdown_code_and_quotes() {
    for (body, expected) in [
        ("@revera-test review", Command::Review(None, None)),
        (
            "Please @REVERA-TEST quick",
            Command::Review(Some(Mode::Quick), None),
        ),
        (
            "(@Revera-Test deep",
            Command::Review(Some(Mode::Deep), None),
        ),
        (
            "@revera-test review standard",
            Command::Review(Some(Mode::Standard), None),
        ),
        (
            "@revera-test review quick",
            Command::Review(Some(Mode::Quick), None),
        ),
        (
            "@revera-test review deep",
            Command::Review(Some(Mode::Deep), None),
        ),
        (
            "@revera-test review this, please.",
            Command::Review(None, None),
        ),
        ("@revera-test review.", Command::Review(None, None)),
        (
            "@revera-test deep!",
            Command::Review(Some(Mode::Deep), None),
        ),
        (
            "@revera-test review deep, thanks",
            Command::Review(Some(Mode::Deep), None),
        ),
        ("@revera-test help", Command::Help),
        ("@revera-test nonsense", Command::Help),
        ("@revera-test", Command::Help),
        (
            "> @revera-test deep\n@revera-test quick",
            Command::Review(Some(Mode::Quick), None),
        ),
        (
            "`@revera-test deep` @revera-test review",
            Command::Review(None, None),
        ),
    ] {
        assert_eq!(
            mentions::command(body, "revera-test", &[]),
            Some(expected),
            "{body}"
        );
    }
    for body in [
        "@revera-test-other review",
        "email@revera-test review",
        "@revera-test_foo quick",
        "@revera-tester review",
        "é@revera-test quick",
        "> @revera-test review",
        "  > @revera-test quick",
        "```rust\n@revera-test deep\n```",
        "~~~~\n@revera-test review\n~~~~",
        "    @revera-test review",
        "\t@revera-test deep",
        "`@revera-test review`",
        "``@revera-test deep``",
        "```\n@revera-test deep",
    ] {
        assert_eq!(mentions::command(body, "revera-test", &[]), None, "{body}");
    }
}

#[test]
fn mention_events_gate_associations_bots_edits_and_non_pr_comments() {
    let preferences = Preferences::default();
    for association in ["OWNER", "MEMBER", "COLLABORATOR"] {
        let mut value = comment("@revera-test review");
        value["comment"]["author_association"] = json!(association);
        assert!(
            mentions::event(&value, "revera-test", &preferences, &[])
                .unwrap()
                .is_some()
        );
    }
    for association in [
        "NONE",
        "CONTRIBUTOR",
        "FIRST_TIMER",
        "FIRST_TIME_CONTRIBUTOR",
        "",
    ] {
        let mut value = comment("@revera-test review");
        value["comment"]["author_association"] = json!(association);
        assert!(
            mentions::event(&value, "revera-test", &preferences, &[])
                .unwrap()
                .is_none()
        );
    }
    for (field, value) in [
        ("action", json!("edited")),
        ("action", json!("deleted")),
        ("issue", json!({"number": 7})),
        (
            "comment",
            json!({"id": 33, "body": "@revera-test review", "author_association": "OWNER",
            "user": {"login": "robot", "type": "Bot"}}),
        ),
        (
            "comment",
            json!({"id": 33, "body": "@revera-test review", "author_association": "OWNER",
            "user": {"login": "Revera-Test[bot]", "type": "User"}}),
        ),
        (
            "comment",
            json!({"id": 33, "body": "@revera-test review", "author_association": "OWNER",
            "user": {"login": "other[bot]", "type": "User"}}),
        ),
    ] {
        let mut payload = comment("@revera-test review");
        payload[field] = value;
        assert!(
            mentions::event(&payload, "revera-test", &preferences, &[])
                .unwrap()
                .is_none()
        );
    }
    let off = Preferences {
        default_trigger: Trigger::Off,
        ..Default::default()
    };
    assert!(
        mentions::event(&comment("@revera-test help"), "revera-test", &off, &[])
            .unwrap()
            .is_none()
    );
}

async fn mention_token(mock: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/app/installations/9/access_tokens"))
        .and(body_json(json!({"repository_ids": [1], "permissions": {
            "pull_requests": "write", "metadata": "read"
        }})))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token": "mention-token"})))
        .expect(1)
        .mount(mock)
        .await;
}

async fn invoke(server: &Server, payload: Value) {
    let request = mentions::event(
        &payload,
        &test_app().slug,
        &server.dashboard.lock().await.preferences,
        &[],
    )
    .unwrap()
    .unwrap();
    mentions::handle(server, &test_app(), request)
        .await
        .unwrap();
}

#[tokio::test]
async fn redelivered_mentions_do_not_repeat_reviews_or_replies_even_after_restart() {
    for command in ["review", "help"] {
        let mock = MockServer::start().await;
        let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
        mention_token(&mock).await;
        if command == "review" {
            Mock::given(method("POST"))
                .and(path("/repos/owner/repo/issues/comments/33/reactions"))
                .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
                .expect(1)
                .mount(&mock)
                .await;
            Mock::given(method("GET"))
                .and(path("/repos/owner/repo/pulls/7"))
                .respond_with(ResponseTemplate::new(200).set_body_json(pr("current")))
                .expect(1)
                .mount(&mock)
                .await;
        } else {
            Mock::given(method("POST"))
                .and(path("/repos/owner/repo/issues/7/comments"))
                .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
                .expect(1)
                .mount(&mock)
                .await;
        }
        let payload = comment(&format!("@revera-test {command}"));
        invoke(&server, payload.clone()).await;
        if command == "review" {
            let (job, _) = server.queue.lock().await.take().unwrap();
            server.transition(&job, "complete", None).await.unwrap();
            server.queue.lock().await.running.remove(&job.key());
        }
        let requests = mock.received_requests().await.unwrap().len();
        invoke(&server, payload.clone()).await;
        assert_eq!(mock.received_requests().await.unwrap().len(), requests);
        assert!(server.queue.lock().await.pending.is_empty());
        let restarted = initialize(
            settings(data.path()),
            runner::Runner::current().unwrap(),
            app::Api::new(mock.uri()).unwrap(),
        )
        .await
        .unwrap();
        invoke(&restarted, payload).await;
        assert_eq!(mock.received_requests().await.unwrap().len(), requests);
        assert!(restarted.queue.lock().await.pending.is_empty());
    }
}

#[tokio::test]
async fn concurrent_duplicate_mentions_admit_one_review_or_help_reply() {
    for command in ["review", "help"] {
        let mock = MockServer::start().await;
        let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
        mention_token(&mock).await;
        if command == "review" {
            Mock::given(method("POST"))
                .and(path("/repos/owner/repo/issues/comments/33/reactions"))
                .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
                .expect(1)
                .mount(&mock)
                .await;
            Mock::given(method("GET"))
                .and(path("/repos/owner/repo/pulls/7"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_millis(100))
                        .set_body_json(pr("current")),
                )
                .expect(1)
                .mount(&mock)
                .await;
        } else {
            Mock::given(method("POST"))
                .and(path("/repos/owner/repo/issues/7/comments"))
                .respond_with(
                    ResponseTemplate::new(201)
                        .set_delay(std::time::Duration::from_millis(100))
                        .set_body_json(json!({"id": 44})),
                )
                .expect(1)
                .mount(&mock)
                .await;
        }
        let payload = comment(&format!("@revera-test {command}"));
        futures_util::future::join_all((0..8).map(|_| invoke(&server, payload.clone()))).await;
        assert_eq!(
            mock.received_requests().await.unwrap().len(),
            if command == "review" { 3 } else { 2 }
        );
        let dashboard = server.dashboard.lock().await;
        assert_eq!(dashboard.jobs.len(), usize::from(command == "review"));
    }
}

#[tokio::test]
async fn closed_webhook_during_delayed_mention_lookup_cannot_resurrect_review() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    mention_token(&mock).await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/issues/comments/33/reactions"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/pulls/7"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(300))
                .set_body_json(pr("head-from-before-close")),
        )
        .expect(1)
        .mount(&mock)
        .await;
    let mut existing = job("previous");
    existing.trigger = "manual".into();
    server.enqueue(existing.clone()).await;
    let (running, cancel) = server.queue.lock().await.take().unwrap();
    let mut pending = job("queued");
    pending.trigger = "manual".into();
    server.enqueue(pending.clone()).await;
    let work = server.clone();
    let lookup = tokio::spawn(async move { invoke(&work, comment("@revera-test review")).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !mock
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|request| request.url.path() == "/repos/owner/repo/pulls/7")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let payload = json!({"action": "closed", "installation": {"id": 9},
        "repository": repository(), "number": 7, "pull_request": pr("previous")});
    let bytes = serde_json::to_vec(&payload).unwrap();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("X-GitHub-Event", "pull_request".parse().unwrap());
    headers.insert(
        "X-Hub-Signature-256",
        signature(&test_app().webhook_secret, &bytes)
            .parse()
            .unwrap(),
    );
    assert_eq!(
        webhook(axum::extract::State(server.clone()), headers, bytes.into()).await,
        axum::http::StatusCode::ACCEPTED
    );
    assert!(*cancel.borrow());
    assert!(server.queue.lock().await.pending.is_empty());
    lookup.await.unwrap();
    assert!(
        server.queue.lock().await.pending.is_empty(),
        "stale lookup re-enqueued a review"
    );
    let dashboard = server.dashboard.lock().await;
    assert_eq!(dashboard.jobs.len(), 2);
    for job in [running, pending] {
        assert_eq!(dashboard.jobs[&job.id].status, "cancelled");
    }
    drop(dashboard);
    // A later comment after reopening gets a fresh lifecycle token, not a
    // permanent closed tombstone for this PR.
    mock.reset().await;
    mention_token(&mock).await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/issues/comments/34/reactions"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 45})))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pr("reopened-head")))
        .expect(1)
        .mount(&mock)
        .await;
    let mut reopened = comment("@revera-test review");
    reopened["comment"]["id"] = json!(34);
    invoke(&server, reopened).await;
    assert_eq!(
        server.queue.lock().await.pending[&(1, 7, Installed)].head(),
        "reopened-head"
    );
}

#[test]
fn recent_mention_claims_are_bounded_persistent_and_repository_scoped() {
    let data = tempfile::tempdir().unwrap();
    let previous: Vec<_> = (0..mentions::RECENT_LIMIT as u64 + 3)
        .map(|comment| (1, comment))
        .collect();
    crate::fsutil::write_atomic_in(
        data.path(),
        "mentions.json",
        &serde_json::to_vec(&previous).unwrap(),
    )
    .unwrap();
    let mut recent = mentions::Recent::load(data.path()).unwrap();
    let latest = previous.last().unwrap().1;
    assert!(!recent.claim(data.path(), 1, latest).unwrap());
    assert!(
        recent.claim(data.path(), 1, 0).unwrap(),
        "oldest claim was not evicted"
    );
    assert!(
        recent.claim(data.path(), 2, latest).unwrap(),
        "another repository was deduplicated"
    );
    let saved: Vec<(u64, u64)> = dashboard::read_json(data.path(), "mentions.json").unwrap();
    assert_eq!(saved.len(), mentions::RECENT_LIMIT);
    assert_eq!(saved[0], (1, 5));
    assert_eq!(saved.last(), Some(&(2, latest)));
    let mut loaded = mentions::Recent::load(data.path()).unwrap();
    assert!(!loaded.claim(data.path(), 1, 0).unwrap());
    assert!(!loaded.claim(data.path(), 2, latest).unwrap());
}

#[test]
fn failed_mention_claim_persistence_does_not_admit_or_remember_command() {
    let data = tempfile::tempdir().unwrap();
    let mut recent = mentions::Recent::load(data.path()).unwrap();
    std::fs::create_dir(data.path().join("mentions.json")).unwrap();
    assert!(recent.claim(data.path(), 1, 33).is_err());
    std::fs::remove_dir(data.path().join("mentions.json")).unwrap();
    assert!(recent.claim(data.path(), 1, 33).unwrap());
    assert!(!recent.claim(data.path(), 1, 33).unwrap());
}

#[tokio::test]
async fn mentions_acknowledge_then_force_current_head_and_ignore_auto_filters() {
    for (text, expected) in [
        ("review", Mode::Deep),
        ("quick", Mode::Quick),
        ("deep", Mode::Deep),
        ("review standard", Mode::Standard),
        ("review quick", Mode::Quick),
        ("strong", Mode::Deep),
        ("review quick strong", Mode::Quick),
    ] {
        let mock = MockServer::start().await;
        let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
        let models = CONFIG.trim_start_matches("models:").replace('\n', "\n  ");
        let presets = format!("{CONFIG}model_presets:\n  strong:{}\n", models.trim_end());
        std::fs::write(&server.config, presets).unwrap();
        {
            let mut dashboard = server.dashboard.lock().await;
            dashboard.preferences.default_trigger = Trigger::Mention;
            dashboard.preferences.default_mode = Mode::Deep;
        }
        mention_token(&mock).await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/issues/comments/33/reactions"))
            .and(body_json(json!({"content": "eyes"})))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
            .expect(1)
            .mount(&mock)
            .await;
        let mut current = pr("current-head-not-webhook-head");
        current["draft"] = json!(true);
        current["user"]["login"] = json!("dependabot[bot]");
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(current))
            .expect(1)
            .mount(&mock)
            .await;
        let (url, task) = http(server.clone()).await;
        let bytes = serde_json::to_vec(&comment(&format!("@revera-test {text}"))).unwrap();
        assert_eq!(
            reqwest::Client::new()
                .post(format!("{url}/webhook"))
                .header("X-GitHub-Event", "issue_comment")
                .header(
                    "X-Hub-Signature-256",
                    signature(&test_app().webhook_secret, &bytes)
                )
                .body(bytes)
                .send()
                .await
                .unwrap()
                .status(),
            202
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), server.notify.notified())
            .await
            .unwrap();
        let queue = server.queue.lock().await;
        let review = &queue.pending[&(1, 7, Installed)];
        assert_eq!(review.head(), "current-head-not-webhook-head");
        assert_eq!(review.mode, expected);
        assert_eq!(
            review.preset.as_deref(),
            text.contains("strong").then_some("strong")
        );
        assert_eq!(review.trigger, "mention");
        assert_eq!(review.comment, Some(33));
        assert!(matches!(
            review.kind,
            events::Kind::Review { force: true, .. }
        ));
        let meta = job_metadata(data.path(), review);
        assert_eq!(meta["mode"], json!(expected));
        assert_eq!(meta["trigger"], "mention");
        drop(queue);
        let requests = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let requests = mock.received_requests().await.unwrap();
                if requests.len() >= 3 {
                    return requests;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(requests[1].url.path(), "/repos/owner/repo/pulls/7");
        assert!(requests[2].url.path().ends_with("/reactions"));
        task.abort();
    }
}

#[test]
fn mention_commands_accept_known_model_presets_with_or_without_a_mode() {
    let presets = ["strong".to_string(), "primary".to_string()];
    let strong = || Some("strong".to_string());
    for (body, expected) in [
        ("@app strong", Command::Review(None, strong())),
        ("@app review strong", Command::Review(None, strong())),
        (
            "@app review deep strong, please",
            Command::Review(Some(Mode::Deep), strong()),
        ),
        (
            "@app Strong quick",
            Command::Review(Some(Mode::Quick), strong()),
        ),
        (
            "@app review primary",
            Command::Review(None, Some("primary".into())),
        ),
        // Prose after the command is not searched for a preset.
        (
            "@app review this strong change",
            Command::Review(None, None),
        ),
        ("@app review weak", Command::Review(None, None)),
        ("@app weak", Command::Help),
    ] {
        assert_eq!(
            mentions::command(body, "app", &presets),
            Some(expected),
            "{body}"
        );
    }
}

#[tokio::test]
async fn help_and_unknown_commands_reply_once_without_reaction_or_review() {
    for text in [
        "help",
        "unknown",
        "summarize this",
        "fix abcde",
        "fix status all",
    ] {
        let mock = MockServer::start().await;
        let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
        mention_token(&mock).await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/issues/7/comments"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
            .expect(1)
            .mount(&mock)
            .await;
        invoke(
            &server,
            comment(&format!("@revera-test {text}\n@revera-test help")),
        )
        .await;
        assert!(server.queue.lock().await.pending.is_empty());
        let requests = mock.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        for command in [
            "review",
            "quick",
            "standard",
            "deep",
            "help",
            "fix [all|<ids>]",
            "fix status",
            "fix cancel",
        ] {
            assert!(body["body"].as_str().unwrap().contains(command));
        }
    }
}

#[tokio::test]
async fn closed_pr_mentions_reply_instead_of_reviewing() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    mention_token(&mock).await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/issues/comments/33/reactions"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
        .expect(0)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"state": "closed"})))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/issues/7/comments"))
        .and(body_json(
            json!({"body": "This pull request is closed; no review was queued."}),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
        .expect(1)
        .mount(&mock)
        .await;
    invoke(&server, comment("@revera-test review")).await;
    assert!(server.queue.lock().await.pending.is_empty());
}

#[tokio::test]
async fn webhook_owner_admission_runs_before_mention_api_work() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (url, task) = http(server.clone()).await;
    let mut payload = comment("@revera-test review");
    payload["repository"]["owner"]["login"] = json!("outside");
    payload["repository"]["full_name"] = json!("outside/repo");
    let bytes = serde_json::to_vec(&payload).unwrap();
    assert_eq!(
        reqwest::Client::new()
            .post(format!("{url}/webhook"))
            .header("X-GitHub-Event", "issue_comment")
            .header(
                "X-Hub-Signature-256",
                signature(&test_app().webhook_secret, &bytes)
            )
            .body(bytes)
            .send()
            .await
            .unwrap()
            .status(),
        202
    );
    assert!(mock.received_requests().await.unwrap().is_empty());
    assert!(server.queue.lock().await.pending.is_empty());
    task.abort();
}

#[test]
fn triggers_gate_webhooks_and_reconcile_but_keep_mention_indexes_warm() {
    for trigger in [Trigger::Auto, Trigger::Mention, Trigger::Off] {
        let prefs = Preferences {
            default_trigger: trigger,
            default_mode: Mode::Quick,
            index_on_push: true,
            ..Default::default()
        };
        let mut payload = json!({"installation": {"id": 9}, "repository": repository(),
            "number": 7, "action": "synchronize", "pull_request": pr("new"),
            "ref": "refs/heads/main"});
        let review = events::map_with_preferences("pull_request", &payload, 42, &prefs).unwrap();
        assert_eq!(
            matches!(review, events::Event::Job(_)),
            trigger == Trigger::Auto
        );
        let index = events::map_with_preferences("push", &payload, 42, &prefs).unwrap();
        assert_eq!(
            matches!(index, events::Event::Job(_)),
            trigger != Trigger::Off
        );
        let mut seen = reconcile::Seen::default();
        let repo = job("").repo;
        seen.observe_with_preferences(&repo, &[pr("old")], &prefs, &Default::default(), false);
        let mut changed = repo.clone();
        changed.pushed_at = "new-push".into();
        let jobs = seen.observe_with_preferences(
            &changed,
            &[pr("new")],
            &prefs,
            &Default::default(),
            false,
        );
        assert_eq!(
            jobs.iter().any(|j| matches!(j.kind, events::Kind::Index)),
            trigger != Trigger::Off
        );
        assert_eq!(
            jobs.iter()
                .any(|j| matches!(j.kind, events::Kind::Review { .. })),
            trigger == Trigger::Auto
        );
        if trigger == Trigger::Auto {
            let auto = jobs
                .iter()
                .find(|j| matches!(j.kind, events::Kind::Review { .. }))
                .unwrap();
            assert_eq!(auto.trigger, "auto");
            assert_eq!(auto.mode, Mode::Quick);
        }
        payload["action"] = json!("closed");
        assert!(matches!(
            events::map_with_preferences("pull_request", &payload, 42, &prefs).unwrap(),
            events::Event::Close(1, 7)
        ));
    }
}

#[test]
fn old_settings_migrate_to_mentions_and_explicit_off_without_legacy_output_fields() {
    for (legacy, expected) in [
        (json!({}), Trigger::Mention),
        (json!({"default_enabled": true}), Trigger::Mention),
        (json!({"default_enabled": false}), Trigger::Off),
    ] {
        let data = tempfile::tempdir().unwrap();
        crate::fsutil::ensure_dir(data.path(), Path::new("jobs")).unwrap();
        let mut value = legacy;
        value["repos"] =
            json!({"owner/off": {"enabled": false}, "owner/inherit": {"enabled": true}});
        crate::fsutil::write_atomic_in(
            data.path(),
            "settings.json",
            &serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        let dashboard =
            dashboard::Dashboard::load(data.path(), &reconcile::Seen::default()).unwrap();
        assert_eq!(dashboard.preferences.default_trigger, expected);
        assert_eq!(dashboard.preferences.default_mode, Mode::Standard);
        assert_eq!(
            dashboard.preferences.repos["owner/off"].trigger,
            Some(Trigger::Off)
        );
        assert_eq!(dashboard.preferences.repos["owner/inherit"].trigger, None);
        assert_eq!(dashboard.preferences.trigger("owner/inherit"), expected);
        let saved = std::fs::read_to_string(data.path().join("settings.json")).unwrap();
        // Compare the entire persisted schema: legacy fields must be absent,
        // while the unrelated external.tracking_enabled key is legitimate.
        assert_eq!(
            serde_json::from_str::<Value>(&saved).unwrap(),
            json!({
                "admins": [], "allowed_owners": [], "default_trigger": expected,
                "owner_accounts": {}, "revoked_owners": [], "revoked_owner_ids": [],
                "default_mode": "standard", "review_drafts": false, "index_on_push": false,
                "skip_authors": ["dependabot[bot]", "renovate[bot]"],
                "repos": {"owner/off": {"trigger": "off", "mode": null, "fixes": null},
                    "owner/inherit": {"trigger": null, "mode": null, "fixes": null}},
                "fixes": super::super::fixes::Policy::default(),
                "external": {"tracking_enabled": false, "poll_minutes": 60,
                    "max_tracked": 25, "max_repo_size_kb": 1048576,
                    "reviews_per_hour": 20, "concurrency": 1,
                    "retention_days": 7, "max_checkouts": 50}
            })
        );
    }
    let fresh = tempfile::tempdir().unwrap();
    crate::fsutil::ensure_dir(fresh.path(), Path::new("jobs")).unwrap();
    let dashboard = dashboard::Dashboard::load(fresh.path(), &reconcile::Seen::default()).unwrap();
    assert_eq!(dashboard.preferences.default_trigger, Trigger::Mention);
    assert_eq!(dashboard.preferences.default_mode, Mode::Standard);
}

fn add_repo(dashboard: &mut dashboard::Dashboard) {
    dashboard.repos.insert(
        "owner/repo".into(),
        dashboard::RepoInfo {
            repo: job("").repo,
            private: false,
            html_url: String::new(),
            has_override: false,
            open_prs: None,
        },
    );
}

#[tokio::test]
async fn repository_settings_api_distinguishes_inheritance_omission_and_legacy_enabled() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, csrf) = administrator(&server).await;
    {
        let mut dashboard = server.dashboard.lock().await;
        dashboard.preferences.default_trigger = Trigger::Mention;
        add_repo(&mut dashboard);
    }
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    for (patch, trigger, mode, trigger_override, mode_override) in [
        (
            json!({"mode": "deep"}),
            "mention",
            "deep",
            Value::Null,
            json!("deep"),
        ),
        (
            json!({"trigger": "auto"}),
            "auto",
            "deep",
            json!("auto"),
            json!("deep"),
        ),
        (
            json!({"mode": null}),
            "auto",
            "standard",
            json!("auto"),
            Value::Null,
        ),
        (
            json!({"trigger": null}),
            "mention",
            "standard",
            Value::Null,
            Value::Null,
        ),
        (
            json!({"enabled": false}),
            "off",
            "standard",
            json!("off"),
            Value::Null,
        ),
        (
            json!({"enabled": true}),
            "mention",
            "standard",
            Value::Null,
            Value::Null,
        ),
    ] {
        assert_eq!(
            client
                .patch(format!("{url}/api/repos/owner/repo"))
                .header("Cookie", &cookie)
                .header("X-Revera-CSRF", &csrf)
                .json(&patch)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        let repos: Value = client
            .get(format!("{url}/api/repos"))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(repos[0]["trigger"], trigger);
        assert_eq!(repos[0]["mode"], mode);
        assert_eq!(repos[0]["trigger_override"], trigger_override);
        assert_eq!(repos[0]["mode_override"], mode_override);
    }
    let mut prefs: Value = client
        .get(format!("{url}/api/settings/server"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prefs["default_trigger"], "mention");
    assert!(prefs.get("default_enabled").is_none());
    prefs["default_trigger"] = json!("auto");
    prefs["default_mode"] = json!("quick");
    assert_eq!(
        client
            .put(format!("{url}/api/settings/server"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&prefs)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        server.dashboard.lock().await.preferences.mode("owner/repo"),
        Mode::Quick
    );
    for patch in [json!({"mode": "extreme"}), json!({"trigger": "enabled"})] {
        assert_eq!(
            client
                .patch(format!("{url}/api/repos/owner/repo"))
                .header("Cookie", &cookie)
                .header("X-Revera-CSRF", &csrf)
                .json(&patch)
                .send()
                .await
                .unwrap()
                .status(),
            422
        );
    }
    task.abort();
}

#[tokio::test]
async fn manual_and_rerun_api_accept_modes_and_off_rejects_new_work() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, csrf) = administrator(&server).await;
    {
        let mut dashboard = server.dashboard.lock().await;
        add_repo(&mut dashboard);
        dashboard.preferences.repos.insert(
            "owner/repo".into(),
            RepoPreference {
                trigger: Some(Trigger::Mention),
                mode: Some(Mode::Quick),
                fixes: None,
                ..Default::default()
            },
        );
    }
    Mock::given(method("POST"))
        .and(path("/app/installations/9/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token": "manual-token"})))
        .expect(3)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pr("current")))
        .expect(3)
        .mount(&mock)
        .await;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let mut id = String::new();
    for (mode, expected, rerun) in [
        (Some("deep"), Mode::Deep, false),
        (Some("standard"), Mode::Standard, true),
        (None, Mode::Quick, false),
    ] {
        let route = if rerun {
            format!("/api/jobs/{id}/rerun")
        } else {
            "/api/repos/owner/repo/pulls/7/review".into()
        };
        let mut request = client
            .post(format!("{url}{route}"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf);
        if let Some(mode) = mode {
            request = request.json(&json!({"mode": mode}));
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        id = body["id"].as_str().unwrap().into();
        let queue = server.queue.lock().await;
        assert_eq!(queue.pending[&(1, 7, Installed)].mode, expected);
        assert_eq!(
            queue.pending[&(1, 7, Installed)].trigger,
            if rerun { "rerun" } else { "manual" }
        );
    }
    server
        .dashboard
        .lock()
        .await
        .preferences
        .repos
        .get_mut("owner/repo")
        .unwrap()
        .trigger = Some(Trigger::Off);
    for route in [
        "/api/repos/owner/repo/pulls/7/review".into(),
        "/api/repos/owner/repo/index".into(),
        format!("/api/jobs/{id}/rerun"),
    ] {
        assert_eq!(
            client
                .post(format!("{url}{route}"))
                .header("Cookie", &cookie)
                .header("X-Revera-CSRF", &csrf)
                .send()
                .await
                .unwrap()
                .status(),
            409
        );
    }
    assert_eq!(server.queue.lock().await.pending[&(1, 7, Installed)].id, id);
    task.abort();
}

#[tokio::test]
async fn overview_exposes_subscription_and_organization_app_settings_url() {
    for subscribed in [false, true] {
        let mock = MockServer::start().await;
        let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
        let (cookie, _) = administrator(&server).await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "events": if subscribed { vec!["issue_comment"] } else { vec!["pull_request"] },
                "owner": {"type": "Organization"}
            })))
            .with_priority(1)
            .expect(1)
            .mount(&mock)
            .await;
        let (url, task) = http(server).await;
        let body: Value = reqwest::Client::new()
            .get(format!("{url}/api/overview"))
            .header("Cookie", cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["app"]["issue_comment_subscribed"], subscribed);
        assert_eq!(
            body["app"]["settings_url"],
            "https://github.com/organizations/owner/settings/apps/revera-test/permissions"
        );
        task.abort();
    }
}

#[test]
fn builtin_profiles_use_deep_panel_and_preserve_validation_and_index_identity() {
    let standard = crate::config::Config::parse(CONFIG, "test").unwrap();
    let mut quick = standard.clone();
    quick.apply_profile("quick").unwrap();
    let mut deep = standard.clone();
    deep.apply_profile("deep").unwrap();
    assert_eq!(
        (
            quick.budget.agent_max_tool_calls,
            quick.budget.agent_max_seconds,
            quick.budget.run_max_seconds
        ),
        (25, 450, 900)
    );
    assert_eq!(
        (
            deep.budget.agent_max_tool_calls,
            deep.budget.agent_max_seconds,
            deep.budget.run_max_seconds
        ),
        (50, 900, 3000)
    );
    assert_eq!(
        deep.review.max_diff_bytes,
        2 * standard.review.max_diff_bytes
    );
    assert_eq!(deep.review.max_findings, 20);
    assert_eq!(quick.budget.run_max_requests, 300);
    assert_eq!(deep.budget.run_max_requests, 900);
    assert_eq!(quick.review.strategy, standard.review.strategy);
    assert_eq!(deep.review.strategy, crate::config::Strategy::Panel);
    for config in [&quick, &deep] {
        assert!(config.review.validate);
        assert_eq!(config.vera.index_identity(), standard.vera.index_identity());
    }
    for strategy in [
        crate::config::Strategy::Panel,
        crate::config::Strategy::Delegated,
    ] {
        for profile in ["quick", "deep"] {
            let mut config = standard.clone();
            config.review.strategy = strategy;
            config.apply_profile(profile).unwrap();
            assert_eq!(config.review.strategy, strategy);
            assert!(config.review.validate);
        }
    }
    let fingerprints: Vec<_> = [&standard, &quick, &deep]
        .into_iter()
        .map(|c| c.review_fingerprint("baseline"))
        .collect();
    assert_ne!(fingerprints[0], fingerprints[1]);
    assert_ne!(fingerprints[1], fingerprints[2]);
    assert_ne!(fingerprints[0], fingerprints[2]);
    let mut custom = crate::config::Config::parse(
        &format!(
            "{CONFIG}profiles:\n  quick:\n    budget: \
        {{agent_max_tool_calls: 77}}\n  deep: {{}}\n"
        ),
        "test",
    )
    .unwrap();
    custom.apply_profile("quick").unwrap();
    assert_eq!(custom.budget.agent_max_tool_calls, 77);
    assert_eq!(
        custom.budget.agent_max_seconds,
        standard.budget.agent_max_seconds
    );
    custom.apply_profile("deep").unwrap();
    assert_eq!(custom.review.max_diff_bytes, standard.review.max_diff_bytes);
    assert_eq!(custom.review.max_findings, standard.review.max_findings);
    let mut user_quick = crate::config::Config::parse(
        &format!(
            "{CONFIG}profiles:\n  quick:\n    budget: \
        {{agent_max_tool_calls: 25, agent_max_seconds: 450, run_max_seconds: 900}}\n"
        ),
        "test",
    )
    .unwrap();
    user_quick.apply_profile("quick").unwrap();
    assert_eq!(user_quick.review_fingerprint("baseline"), fingerprints[1]);
}

#[tokio::test]
async fn failed_pr_lookup_adds_confused_without_eyes_reaction() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    mention_token(&mock).await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/issues/comments/33/reactions"))
        .and(body_json(json!({"content": "eyes"})))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
        .expect(0)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/issues/comments/33/reactions"))
        .and(body_json(json!({"content": "confused"})))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/pulls/7"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&mock)
        .await;
    let request = mentions::event(
        &comment("@revera-test review"),
        "revera-test",
        &Preferences::default(),
        &[],
    )
    .unwrap()
    .unwrap();
    assert!(
        mentions::handle(&server, &test_app(), request)
            .await
            .is_err()
    );
    assert!(server.queue.lock().await.pending.is_empty());
}

// A local smart-git transport exercises the actual fetch/retry path without
// changing PATH or contacting GitHub. Only this fixture enables ext transport.
async fn fetch_fixture(
    mock: &MockServer,
    permanent: bool,
    child: &str,
) -> (tempfile::TempDir, Arc<Server>, events::Job) {
    let (data, server) = server(
        mock,
        runner::Runner {
            executable: "/bin/sh".into(),
            prefix: vec!["-c".into(), child.into(), "child".into()],
        },
        true,
    )
    .await;
    let source = crate::fsutil::ensure_dir(data.path(), Path::new("source")).unwrap();
    git(&source, &["init", "-q"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    git(&source, &["config", "user.name", "test"]);
    git(
        &source,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ],
    );
    let head = crate::git::current_head(&source).await.unwrap();
    git(&source, &["update-ref", "refs/pull/7/head", &head]);
    let ws = crate::fsutil::ensure_dir(data.path(), Path::new("repos/owner/repo")).unwrap();
    git(
        &ws,
        &["clone", "--no-checkout", source.to_str().unwrap(), "."],
    );
    git(&ws, &["config", "protocol.ext.allow", "always"]);
    let transport = data.path().join("transport.sh");
    let count = data.path().join("attempts");
    let script = format!(
        "n=0; [ ! -f '{count}' ] || n=$(cat '{count}')\nn=$((n+1)); echo $n > '{count}'\n\
         if [ $n -eq 1 ] || [ '{permanent}' = true ]; then echo 'error: RPC failed; HTTP 404' >&2; exit 1; fi\n\
         exec git-upload-pack '{source}'\n",
        count = count.display(),
        source = source.display(),
    );
    crate::fsutil::write_output(data.path(), &transport, script.as_bytes()).unwrap();
    git(
        &ws,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("ext::sh {}", transport.display()),
        ],
    );
    let mut current = job(&head);
    if let events::Kind::Review { pr, .. } = &mut current.kind {
        pr["base"]["sha"] = json!(head);
    }
    (data, server, current)
}

async fn review_check_mocks(mock: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/app/installations/9/access_tokens"))
        .and(body_json(json!({"repository_ids": [1], "permissions": {
            "contents": "read", "pull_requests": "write", "checks": "write", "metadata": "read"
        }})))
        .respond_with(
            ResponseTemplate::new(201).set_body_json(json!({"token": "fetch-review-token"})),
        )
        .expect(1)
        .mount(mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/check-runs"))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(json!({"id": 100, "html_url": "https://github.com/check/100"})),
        )
        .expect(1)
        .mount(mock)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/owner/repo/check-runs/100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 100})))
        .expect(1)
        .mount(mock)
        .await;
}

#[tokio::test]
async fn transient_git_fetch_is_retried_and_review_proceeds() {
    let mock = MockServer::start().await;
    let (data, server, current) = fetch_fixture(&mock, false,
        "while [ $# -gt 0 ]; do if [ \"$1\" = --out ]; then shift; out=$1; fi; shift; done; \
         printf '%s' '{\"status\":\"complete\",\"findings\":[],\"plan\":{\"summary_markdown\":\"clean\"}}' > \"$out\""
    ).await;
    review_check_mocks(&mock).await;
    let (_tx, rx) = tokio::sync::watch::channel(false);
    runner::run(server.clone(), &current, rx).await;
    assert_eq!(
        server.dashboard.lock().await.jobs[&current.id].status,
        "complete"
    );
    assert_eq!(
        std::fs::read_to_string(data.path().join("attempts"))
            .unwrap()
            .trim(),
        "2"
    );
    let log = std::fs::read_to_string(data.path().join("jobs").join(&current.id).join("log.txt"))
        .unwrap();
    assert_eq!(log.matches("retrying").count(), 1);
    let requests = mock.received_requests().await.unwrap();
    let check: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    assert_eq!(check["conclusion"], "success");
    assert!(!requests.iter().any(|r| r.url.path().ends_with("/comments")));
}

#[tokio::test]
async fn failed_git_fetch_completes_early_check_and_notifies_auto_and_mention_reviews() {
    for mention in [false, true] {
        let mock = MockServer::start().await;
        let (data, server, mut current) = fetch_fixture(&mock, true, "exit 99").await;
        if mention {
            current.trigger = "mention".into();
            current.comment = Some(33);
        }
        review_check_mocks(&mock).await;
        mention_token(&mock).await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/issues/7/comments"))
            .and(header("authorization", "Bearer mention-token"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 55})))
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/issues/comments/33/reactions"))
            .and(body_json(json!({"content": "confused"})))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
            .expect(u64::from(mention))
            .mount(&mock)
            .await;
        let (_tx, rx) = tokio::sync::watch::channel(false);
        runner::run(server.clone(), &current, rx).await;
        assert_eq!(
            std::fs::read_to_string(data.path().join("attempts"))
                .unwrap()
                .trim(),
            "3"
        );
        let dashboard = server.dashboard.lock().await;
        let summary = &dashboard.jobs[&current.id];
        assert_eq!(summary.status, "failed");
        let reason = summary.reason.as_deref().unwrap();
        assert_eq!(
            reason,
            "error: git fetch failed after 3 attempts (see job log)"
        );
        assert_eq!(
            summary.check_run_url.as_deref(),
            Some("https://github.com/check/100")
        );
        assert!(!summary.check.as_ref().unwrap().pending);
        let link = format!("https://revera.example.com/reviews/{}", current.id);
        let requests = mock.received_requests().await.unwrap();
        let create = requests
            .iter()
            .find(|r| r.url.path().ends_with("/check-runs"))
            .unwrap();
        let body: Value = serde_json::from_slice(&create.body).unwrap();
        assert_eq!(body["head_sha"], current.head());
        let check = requests
            .iter()
            .find(|r| r.method.as_str() == "PATCH")
            .unwrap();
        let body: Value = serde_json::from_slice(&check.body).unwrap();
        assert_eq!(body["conclusion"], "failure");
        for expected in [reason, &link] {
            assert!(
                body["output"]["summary"]
                    .as_str()
                    .unwrap()
                    .contains(expected)
            );
        }
        let comment = requests
            .iter()
            .find(|r| r.url.path().ends_with("/issues/7/comments"))
            .unwrap();
        let body: Value = serde_json::from_slice(&comment.body).unwrap();
        for expected in [reason, &link, "@revera-test review", &current.head()[..7]] {
            assert!(body["body"].as_str().unwrap().contains(expected));
        }
        drop(dashboard);
    }
}

#[tokio::test]
async fn cancelled_review_does_not_post_failure_comment_or_reaction() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let mut current = job(&"a".repeat(40));
    current.comment = Some(33);
    let (_tx, rx) = tokio::sync::watch::channel(true);
    runner::run(server.clone(), &current, rx).await;
    assert_eq!(
        server.dashboard.lock().await.jobs[&current.id].status,
        "cancelled"
    );
    assert!(
        !mock
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.method.as_str() == "POST")
    );
}

#[tokio::test]
async fn published_failure_summary_skips_comment_but_still_reacts_to_mention() {
    let mock = MockServer::start().await;
    let (_data, server, mut current) = fetch_fixture(&mock, false,
        "while [ $# -gt 0 ]; do if [ \"$1\" = --out ]; then shift; out=$1; fi; shift; done; \
         printf '%s' '{\"status\":\"failed\",\"publication\":{\"summary_comment_id\":123}}' > \"$out\"; \
         echo 'error: model failed'; exit 1"
    ).await;
    current.comment = Some(33);
    review_check_mocks(&mock).await;
    mention_token(&mock).await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/issues/comments/33/reactions"))
        .and(body_json(json!({"content": "confused"})))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 44})))
        .expect(1)
        .mount(&mock)
        .await;
    let (_tx, rx) = tokio::sync::watch::channel(false);
    runner::run(server.clone(), &current, rx).await;
    assert_eq!(
        server.dashboard.lock().await.jobs[&current.id].status,
        "failed"
    );
    assert!(
        !mock
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path().ends_with("/issues/7/comments"))
    );
}
