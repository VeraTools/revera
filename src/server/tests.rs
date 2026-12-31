use super::events::Source::Installed;
use super::*;
use aws_lc_rs::{encoding::AsDer, signature::KeyPair};
use base64::{Engine, prelude::BASE64_STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{path::Path, sync::OnceLock};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, header, method, path},
};

pub(super) fn test_app() -> app::App {
    static APP: OnceLock<app::App> = OnceLock::new();
    APP.get_or_init(|| {
        let key = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            BASE64_STANDARD.encode(key.as_der().unwrap().as_ref())
        );
        app::App {
            id: 42,
            slug: "revera-test".into(),
            client_id: "client".into(),
            client_secret: "test-client-secret".into(),
            name: "Revera test".into(),
            pem,
            webhook_secret: "test-webhook-secret".into(),
            owner: "owner".into(),
            html_url: "https://github.com/apps/revera-test".into(),
        }
    })
    .clone()
}

fn repository() -> Value {
    json!({"id": 1, "full_name": "owner/repo", "owner": {"login": "owner"},
        "default_branch": "main", "pushed_at": "one"})
}

fn pr(head: &str) -> Value {
    json!({
        "number": 7, "title": "PR", "body": "", "draft": false, "state": "open",
        "user": {"login": "human"},
        "head": {"sha": head, "ref": "topic", "repo": {"full_name": "owner/repo"}},
        "base": {"sha": "b".repeat(40), "ref": "main"}
    })
}

fn job(head: &str) -> events::Job {
    events::Job {
        preset: None,
        id: uuid::Uuid::new_v4().simple().to_string(),
        trigger: "webhook".into(),
        comment: None,
        mode: dashboard::Mode::Standard,
        repo: events::Repo::parse(&repository(), 9).unwrap(),
        kind: events::Kind::Review {
            number: 7,
            pr: pr(head),
            force: false,
        },
    }
}

fn signature(secret: &str, bytes: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(bytes);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

#[test]
fn webhook_signatures_and_setup_tokens() {
    let body = b"{\"a\":1}";
    let signed = signature("secret", body);
    assert!(app::signature_valid("secret", body, &signed));
    for bad in ["", "sha1=abc", "sha256=not-hex", "sha256=00"] {
        assert!(!app::signature_valid("secret", body, bad));
    }
    assert!(!app::signature_valid("other", body, &signed));
    assert!(!app::signature_valid("secret", b"{}", &signed));
    assert!(app::token_matches("bootstrap-token", "bootstrap-token"));
    assert!(!app::token_matches("bootstrap-token", "bootstrap-tokeN"));
    assert!(!app::token_matches("bootstrap-token", ""));
}

#[test]
fn event_mapping() {
    let mut v = json!({
        "installation": {"id": 9}, "repository": repository(), "number": 7,
        "pull_request": pr(&"a".repeat(40))
    });
    for action in ["opened", "reopened", "synchronize", "ready_for_review"] {
        v["action"] = json!(action);
        assert!(matches!(
            events::map("pull_request", &v, 42).unwrap(),
            events::Event::Job(_)
        ));
    }
    v["pull_request"]["draft"] = json!(true);
    assert!(matches!(
        events::map("pull_request", &v, 42).unwrap(),
        events::Event::Ignore
    ));
    v["pull_request"]["draft"] = json!(false);
    for bot in ["dependabot[bot]", "renovate[bot]"] {
        v["pull_request"]["user"]["login"] = json!(bot);
        assert!(matches!(
            events::map("pull_request", &v, 42).unwrap(),
            events::Event::Ignore
        ));
    }
    v["action"] = json!("closed");
    assert!(matches!(
        events::map("pull_request", &v, 42).unwrap(),
        events::Event::Close(1, 7)
    ));
    v["ref"] = json!("refs/heads/topic");
    assert!(matches!(
        events::map("push", &v, 42).unwrap(),
        events::Event::Ignore
    ));
    v["ref"] = json!("refs/heads/main");
    assert!(matches!(
        events::map("push", &v, 42).unwrap(),
        events::Event::Job(events::Job {
            kind: events::Kind::Index,
            ..
        })
    ));
    v["action"] = json!("rerequested");
    v["check_run"] = json!({"name": "Revera", "external_id": "7", "app": {"id": 42}});
    assert!(matches!(
        events::map("check_run", &v, 42).unwrap(),
        events::Event::Rerequest(_, 7, None)
    ));
    v["check_run"]["external_id"] = json!("7:job");
    assert!(matches!(
        events::map("check_run", &v, 42).unwrap(),
        events::Event::Rerequest(_, 7, Some(job)) if job == "job"
    ));
    v["check_run"]["app"]["id"] = json!(99);
    assert!(matches!(
        events::map("check_run", &v, 42).unwrap(),
        events::Event::Ignore
    ));
    v["action"] = json!("deleted");
    assert!(matches!(
        events::map("installation", &v, 42).unwrap(),
        events::Event::RemoveInstallation(9)
    ));
    v["action"] = json!("removed");
    v["repositories_removed"] = json!([repository()]);
    assert!(matches!(
        events::map("installation_repositories", &v, 42).unwrap(),
        events::Event::RemoveRepos(_)
    ));
    let mut invalid = repository();
    invalid["full_name"] = json!("owner/..");
    assert!(events::Repo::parse(&invalid, 9).is_err());
}

#[test]
fn webhook_and_rest_pushed_at_compare_equal() {
    let mut rest = repository();
    rest["pushed_at"] = json!("2025-06-22T01:38:37Z");
    let mut webhook = repository();
    webhook["pushed_at"] = json!(1750556317);
    let rest = events::Repo::parse(&rest, 9).unwrap();
    assert_eq!(rest.pushed_at, "1750556317");
    assert_eq!(
        rest.pushed_at,
        events::Repo::parse(&webhook, 9).unwrap().pushed_at
    );
}

#[test]
fn queue_coalesces_cancels_and_serializes() {
    let mut queue = queue::Queue::default();
    queue.enqueue(job("one"));
    queue.enqueue(job("two"));
    assert_eq!(queue.pending.len(), 1);
    let (running, cancel) = queue.take().unwrap();
    assert_eq!(running.head(), "two");
    queue.enqueue(job("two"));
    assert!(queue.pending.is_empty());
    assert!(!*cancel.borrow());
    queue.enqueue(job("three"));
    assert!(*cancel.borrow());
    assert_eq!(queue.pending.len(), 1);
    let mut index = job("");
    index.kind = events::Kind::Index;
    queue.enqueue(index.clone());
    queue.enqueue(index);
    assert_eq!(queue.pending.len(), 2);
    assert!(queue.take().is_none(), "same repository cannot run twice");
    let mut other = job("four");
    other.repo.id = 2;
    other.repo.full_name = "owner/other".into();
    queue.enqueue(other);
    assert_eq!(queue.take().unwrap().0.repo.id, 2);
    queue.close((1, 7, Installed));
    assert!(!queue.pending.contains_key(&(1, 7, Installed)));
}

#[test]
fn reconcile_no_backfill_and_finished_only() {
    let mut seen = reconcile::Seen::default();
    let mut current = job("one");
    assert!(seen.observe(&current.repo, &[pr("one")]).is_empty());
    assert!(seen.observe(&current.repo, &[pr("one")]).is_empty());
    let jobs = seen.observe(&current.repo, &[pr("two")]);
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        seen.0[&1].heads[&7], "one",
        "enqueue never records a finished head"
    );
    current = job("two");
    seen.finished(&current, None);
    assert!(seen.observe(&current.repo, &[pr("two")]).is_empty());
    current.repo.pushed_at = "changed".into();
    assert!(matches!(
        seen.observe(&current.repo, &[pr("two")])[0].kind,
        events::Kind::Index
    ));
    current.kind = events::Kind::Index;
    seen.finished(&current, None);
    assert!(seen.observe(&current.repo, &[pr("two")]).is_empty());
    let mut draft = pr("three");
    draft["draft"] = json!(true);
    assert!(seen.observe(&current.repo, &[draft]).is_empty());
}

#[test]
fn finished_webhook_before_first_reconcile_does_not_backfill_other_prs() {
    let mut seen = reconcile::Seen::default();
    let current = job("finished");
    seen.finished(&current, None);
    let mut older = pr("already-open");
    older["number"] = json!(8);
    assert!(
        seen.observe(&current.repo, &[pr("finished"), older])
            .is_empty()
    );
}

#[test]
fn forced_same_head_queues_without_cancelling_running_review() {
    let mut queue = queue::Queue::default();
    queue.enqueue(job("same"));
    let (_, cancel) = queue.take().unwrap();
    let mut forced = job("same");
    if let events::Kind::Review { force, .. } = &mut forced.kind {
        *force = true;
    }
    queue.enqueue(forced);
    assert_eq!(queue.pending.len(), 1);
    assert!(!*cancel.borrow());
}

#[test]
fn jwt_signs_and_verifies_generated_key() {
    let app = test_app();
    let encoded = app
        .pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect::<String>();
    let key =
        aws_lc_rs::rsa::KeyPair::from_pkcs8(&BASE64_STANDARD.decode(encoded).unwrap()).unwrap();
    let token = app.jwt().unwrap();
    let decoded = jsonwebtoken::decode::<Value>(
        &token,
        &jsonwebtoken::DecodingKey::from_rsa_der(key.public_key().as_ref()),
        &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256),
    )
    .unwrap();
    let now = crate::timeutil::now_unix();
    assert_eq!(decoded.claims["iss"], "42");
    assert!((decoded.claims["iat"].as_i64().unwrap() - (now - 60)).abs() <= 1);
    assert!((decoded.claims["exp"].as_i64().unwrap() - (now + 540)).abs() <= 1);
}

#[test]
fn manifest_fields() {
    let v = app::manifest("https://review.example.com", "revera-example", false, false);
    assert_eq!(v["name"], "revera-example");
    assert_eq!(v["public"], false);
    assert_eq!(v["url"], "https://github.com/VeraTools/revera");
    assert_eq!(
        v["hook_attributes"]["url"],
        "https://review.example.com/webhook"
    );
    assert_eq!(
        v["redirect_url"],
        "https://review.example.com/setup/callback"
    );
    assert_eq!(v["setup_url"], "https://review.example.com/repositories");
    assert_eq!(v["setup_on_update"], true);
    assert_eq!(
        v["default_permissions"],
        json!({"contents": "read", "pull_requests": "write", "checks": "write",
            "metadata": "read", "issues": "read"})
    );
    assert_eq!(
        v["default_events"],
        json!(["pull_request", "push", "check_run", "issue_comment"])
    );
}

#[test]
fn conclusions_and_summary_stripping() {
    let report = json!({"status": "complete", "findings": [],
        "plan": {"summary_markdown": "hello<!-- revera-state:secret --> world"}});
    assert_eq!(
        runner::conclusion(0, Some(&report), false),
        ("success", "No findings".into(), "hello world".into())
    );
    let mut finding = report.clone();
    finding["findings"] = json!([{"validation_status": "accepted"}]);
    assert_eq!(runner::conclusion(0, Some(&finding), false).0, "neutral");
    assert_eq!(runner::conclusion(0, Some(&finding), false).1, "1 findings");
    assert_eq!(runner::conclusion(2, Some(&report), false).0, "neutral");
    assert_eq!(runner::conclusion(1, Some(&report), false).0, "failure");
    assert_eq!(runner::conclusion(0, None, false).0, "failure");
    assert_eq!(runner::conclusion(0, Some(&report), true).0, "cancelled");
    assert_eq!(runner::strip_state("x<!-- revera-state:unfinished"), "x");
    assert!(runner::strip_state(&"é".repeat(40000)).len() <= 65535);
}

const CONFIG: &str = "models:
  investigator:
    protocol: openai-chat
    base_url: https://api.example.com/v1
    api_key_env: REVIEW_API_KEY
    model: test-model
";

fn settings(data: &Path) -> Settings {
    Settings {
        public_url: "https://revera.example.com".into(),
        listen: "127.0.0.1:0".parse().unwrap(),
        data_dir: data.into(),
        config: None,
        concurrency: 2,
        reconcile_minutes: 10,
    }
}

async fn server(
    mock: &MockServer,
    runner: runner::Runner,
    configured: bool,
) -> (tempfile::TempDir, Arc<Server>) {
    let data = tempfile::tempdir().unwrap();
    mock_registration(mock).await;
    // Preserve the automatic-review and push-indexing scenarios of these fixtures.
    dashboard::write_preferences(
        data.path(),
        &dashboard::Preferences {
            default_trigger: dashboard::Trigger::Auto,
            index_on_push: true,
            ..Default::default()
        },
    )
    .unwrap();
    crate::fsutil::write_atomic_in(data.path(), "revera.yaml", CONFIG.as_bytes()).unwrap();
    if configured {
        crate::fsutil::write_secret_atomic(
            data.path(),
            "app.json",
            &serde_json::to_vec(&test_app()).unwrap(),
        )
        .unwrap();
    }
    let server = initialize(
        settings(data.path()),
        runner,
        app::Api::new(mock.uri())
            .unwrap()
            .with_oauth_url(format!("{}/login/oauth/access_token", mock.uri())),
    )
    .await
    .unwrap();
    (data, server)
}

async fn mock_registration(mock: &MockServer) {
    Mock::given(method("GET")).and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "owner": {"login": "owner", "type": "User"},
            "permissions": {"contents": "read", "pull_requests": "write", "checks": "write", "metadata": "read", "issues": "read"},
            "events": ["pull_request", "push", "check_run", "issue_comment"]
        }))).mount(mock).await;
}

async fn http(server: Arc<Server>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router(server)).await.unwrap();
    });
    (url, task)
}

#[tokio::test]
async fn operator_paths_and_proxy_url_prefix_are_supported() {
    let mock = MockServer::start().await;
    let scratch = tempfile::tempdir().unwrap();
    let data = crate::fsutil::ensure_dir(scratch.path(), Path::new("data")).unwrap();
    crate::fsutil::write_atomic_in(&data, "revera.yaml", CONFIG.as_bytes()).unwrap();
    let mut options = settings(&scratch.path().join("unused/../data"));
    options.public_url = "https://review.example.com/revera/".into();
    let server = initialize(
        options,
        runner::Runner::current().unwrap(),
        app::Api::new(mock.uri()).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(server.settings.data_dir, data);
    assert_eq!(
        server.settings.public_url,
        "https://review.example.com/revera"
    );
    assert_eq!(
        app::manifest(&server.settings.public_url, "revera", false, false)["hook_attributes"]["url"],
        "https://review.example.com/revera/webhook"
    );
}

#[tokio::test]
async fn setup_gating_state_and_signature_before_json() {
    let mock = MockServer::start().await;
    let (data, server) = server(&mock, runner::Runner::current().unwrap(), false).await;
    let token = server.setup.lock().await.token.clone().unwrap();
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let denied = client
        .get(format!("{url}/setup?token=bad"))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 401);
    assert!(denied.headers().get("set-cookie").is_none());
    assert_eq!(
        client
            .get(format!("{url}/setup/callback?code=abc&state=bad"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let form = client
        .get(format!("{url}/setup?token={token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(form.status(), 200);
    assert!(
        form.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .starts_with("revera_setup=")
    );
    let cookie = form.headers()["set-cookie"].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap().to_owned();
    for (header, authorized) in [(None, false), (Some(cookie), true)] {
        let mut request = client.get(format!("{url}/api/session"));
        if let Some(header) = header {
            request = request.header("cookie", header);
        }
        let session: Value = request.send().await.unwrap().json().await.unwrap();
        assert_eq!(session["setup"]["authorized"], authorized);
    }
    let manifest: Value = client
        .get(format!("{url}/api/setup/manifest?token={token}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(manifest["manifest"]["name"], "revera-example");
    assert_eq!(
        manifest["manifest"]["callback_urls"],
        json!(["https://revera.example.com/auth/callback"])
    );
    let app = test_app();
    let mut value = serde_json::to_value(&app).unwrap();
    value["owner"] = json!({"login": "owner"});
    Mock::given(method("POST"))
        .and(path("/app-manifests/abc/conversions"))
        .respond_with(ResponseTemplate::new(201).set_body_json(value))
        .expect(1)
        .mount(&mock)
        .await;
    let response = client
        .get(format!("{url}/setup/callback?code=abc&state={token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 303);
    assert_eq!(
        response.headers()["location"],
        "https://revera.example.com/auth/login"
    );
    assert!(!data.path().join("setup-token").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(data.path().join("app.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let reload = client
        .get(format!("{url}/setup?token={token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(reload.status(), 200);
    assert!(reload.headers().get("set-cookie").is_none());
    for path in ["setup/callback", "api/setup/manifest"] {
        assert_eq!(
            client
                .get(format!("{url}/{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }
    assert_eq!(
        client
            .get(format!("{url}/api/settings"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let bad = b"not JSON";
    assert_eq!(
        client
            .post(format!("{url}/webhook"))
            .header("X-Hub-Signature-256", "bad")
            .body(bad.to_vec())
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .post(format!("{url}/webhook"))
            .header("X-Hub-Signature-256", signature(&app.webhook_secret, bad))
            .body(bad.to_vec())
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    server.enqueue(job("private-head")).await;
    let status = client
        .get(format!("{url}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!status.contains("owner/repo"));
    assert!(!status.contains("private-head"));
    assert!(server.allowed(&app, "OWNER"));
    assert!(!server.allowed(&app, "other"));
    task.abort();
}

#[test]
fn child_environment_is_token_scoped() {
    let app = test_app();
    let env = runner::child_env(
        "CUSTOM_TOKEN",
        "installation-token",
        Path::new("/data"),
        "owner/repo",
    );
    let map: std::collections::BTreeMap<_, _> = env.into_iter().collect();
    assert_eq!(map["CUSTOM_TOKEN"], "installation-token");
    assert_eq!(map["XDG_CACHE_HOME"], "/data/cache/owner/repo");
    assert_eq!(map["GIT_CONFIG_COUNT"], "3");
    assert_eq!(map["GIT_CONFIG_KEY_1"], "gc.autoDetach");
    assert_eq!(map["GIT_CONFIG_KEY_2"], "maintenance.autoDetach");
    assert_eq!(
        map["GIT_CONFIG_KEY_0"],
        "http.https://github.com/.extraheader"
    );
    assert_eq!(
        map["GIT_CONFIG_VALUE_0"],
        format!(
            "AUTHORIZATION: basic {}",
            BASE64_STANDARD.encode("x-access-token:installation-token")
        )
    );
    assert!(
        map.values()
            .all(|value| !value.contains(&app.pem) && !value.contains(&app.webhook_secret))
    );
}

fn git(directory: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(directory)
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn injectable_child_runs_with_base_config_and_completes_check() {
    for mode in [
        dashboard::Mode::Quick,
        dashboard::Mode::Standard,
        dashboard::Mode::Deep,
    ] {
        let mock = MockServer::start().await;
        let script_dir = tempfile::tempdir().unwrap();
        let script = script_dir.path().join("child.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
[ "$CUSTOM_TOKEN" = 'installation-token' ] || exit 1
[ "$GIT_CONFIG_COUNT" = 3 ] || exit 1
profile=standard
guidance=inherit
notes=unset
playbook=unset
while [ $# -gt 0 ]; do
  case $1 in
    --out) out=$2; shift;;
    --bot-login) [ "$2" = 'revera-test[bot]' ] || exit 1; shift;;
    --config) [ "$2" = revera.yaml ] || exit 1; shift;;
    --profile) profile=$2; shift;;
    --guidance) guidance=$2; shift;;
    --notes-file) [ -f "$2" ] || exit 1; notes=$(cat "$2"); shift;;
    --playbook-dir) [ "$(cat "$2/reviewer.md")" = 'Server method' ] || exit 1; playbook=$2; shift;;
  esac
  shift
done
[ "$profile" = "$EXPECTED_PROFILE" ] || exit 1
if [ "$profile" = quick ]; then [ "$playbook" = unset ] || exit 1;
else [ "$playbook" != unset ] || exit 1; fi
case $profile in
  quick) [ "$guidance" = inherit ] && [ "$notes" = unset ] || exit 1;;
  standard) [ "$guidance" = skills ] && [ "$notes" = 'inspect migrations' ] || exit 1;;
  deep) [ "$guidance" = agents ] && [ "$(printf %s "$notes" | head -c 6)" = xxxxxx ] \
    && [ "$(printf %s "$notes" | wc -c)" = 7986 ] || exit 1;;
esac
echo installation-token
cat > "$out" <<'JSON'
{"status":"complete","findings":[],
 "plan":{"summary_markdown":"clean<!-- revera-state:hidden -->"}}
JSON
"#,
        )
        .unwrap();
        let runner = runner::Runner {
            executable: "/bin/sh".into(),
            prefix: vec![script.display().to_string()],
        };
        let (data, server) = server(&mock, runner, true).await;
        if mode != dashboard::Mode::Quick {
            crate::fsutil::write_repo_file(
                data.path(),
                Path::new("playbook/reviewer.md"),
                b"Server method",
            )
            .unwrap();
        }
        server.dashboard.lock().await.preferences.repos.insert(
            "owner/repo".into(),
            dashboard::RepoPreference {
                guidance: match mode {
                    dashboard::Mode::Quick => None,
                    dashboard::Mode::Standard => Some(crate::config::GuidanceMode::Skills),
                    dashboard::Mode::Deep => Some(crate::config::GuidanceMode::Agents),
                },
                notes: match mode {
                    dashboard::Mode::Quick => None,
                    dashboard::Mode::Standard => Some("inspect migrations".into()),
                    // trimmed to fit after the base config's 12-character notes
                    _ => Some("x".repeat(crate::guidance::MAX_NOTES_CHARS)),
                },
                ..Default::default()
            },
        );
        server.dashboard.lock().await.secrets.insert(
            "EXPECTED_PROFILE".into(),
            mode.profile().unwrap_or("standard").into(),
        );
        let source = script_dir.path().join("source");
        std::fs::create_dir(&source).unwrap();
        git(&source, &["init", "-q"]);
        git(&source, &["config", "user.email", "test@example.com"]);
        git(&source, &["config", "user.name", "test"]);
        let review = if mode == dashboard::Mode::Deep {
            "review:\n  notes: global focus\n"
        } else {
            ""
        };
        std::fs::write(
            source.join("revera.yaml"),
            format!("{CONFIG}{review}github:\n  token_env: CUSTOM_TOKEN\n"),
        )
        .unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-qm", "base"]);
        let head = crate::git::current_head(&source).await.unwrap();
        git(&source, &["update-ref", "refs/pull/7/head", &head]);
        let ws = crate::fsutil::ensure_dir(data.path(), Path::new("repos/owner/repo")).unwrap();
        git(
            &ws,
            &["clone", "--no-checkout", source.to_str().unwrap(), "."],
        );
        let mut current = job(&head);
        current.trigger = "mention".into();
        current.mode = mode;
        if let events::Kind::Review { pr, .. } = &mut current.kind {
            pr["base"]["sha"] = json!(head);
        }
        Mock::given(method("POST"))
            .and(path("/app/installations/9/access_tokens"))
            .and(body_json(json!({"repository_ids": [1], "permissions": {
                "contents": "read", "pull_requests": "write", "checks": "write", "metadata": "read"
            }})))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({"token": "installation-token"})),
            )
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/check-runs"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 100})))
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/repos/owner/repo/check-runs/100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 100})))
            .expect(1)
            .mount(&mock)
            .await;
        let (_tx, rx) = tokio::sync::watch::channel(false);
        runner::run(server.clone(), &current, rx).await;
        assert_eq!(server.seen.lock().await.0[&1].heads[&7], current.head());
        let requests = mock.received_requests().await.unwrap();
        let check: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
        assert_eq!(check["conclusion"], "success");
        assert_eq!(check["output"]["summary"], "clean");
        let logs: Vec<_> = std::fs::read_dir(data.path().join("jobs"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("log.txt"))
            .filter(|p| p.is_file())
            .collect();
        assert_eq!(logs.len(), 1);
        let log = std::fs::read_to_string(&logs[0]).unwrap();
        assert!(!log.contains("installation-token"));
        assert!(log.contains("[REDACTED]"));
        let meta: Value = serde_json::from_slice(
            &std::fs::read(data.path().join("jobs").join(&current.id).join("meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["status"], "complete");
        assert!(meta["started_at"].is_string());
        assert!(meta["finished_at"].is_string());
        assert_eq!(meta["mode"], json!(mode));
        assert_eq!(meta["trigger"], "mention");
    }
}

#[tokio::test]
async fn reconcile_api_first_sighting_and_stale_head_are_not_backfilled() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 9, "account": {"login": "owner"}},
            {"id": 10, "account": {"login": "outside"}}
        ])))
        .expect(3)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/app/installations/9/access_tokens"))
        .and(body_json(json!({"permissions": {
            "contents": "read", "pull_requests": "read", "metadata": "read"
        }})))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token": "reconcile-token"})))
        .expect(3)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"repositories": [repository()]})),
        )
        .expect(3)
        .mount(&mock)
        .await;
    let first = Mock::given(method("GET"))
        .and(path("/repos/owner/repo/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([pr("first")])))
        .expect(1)
        .mount_as_scoped(&mock)
        .await;
    reconcile::once(&server).await.unwrap();
    assert!(server.queue.lock().await.pending.is_empty());
    assert_eq!(
        server.dashboard.lock().await.repos["owner/repo"].open_prs,
        Some(1)
    );
    drop(first);
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([pr("later")])))
        .expect(2)
        .mount(&mock)
        .await;
    reconcile::once(&server).await.unwrap();
    assert_eq!(
        server.queue.lock().await.pending[&(1, 7, Installed)].head(),
        "later"
    );
    assert_eq!(server.seen.lock().await.0[&1].heads[&7], "first");
    reconcile::once(&server).await.unwrap();
    assert_eq!(server.queue.lock().await.pending.len(), 1);
}

#[tokio::test]
async fn superseding_reviews_record_replacement_head_in_metadata() {
    for running in [false, true] {
        let mock = MockServer::start().await;
        let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
        let current = job(&"a".repeat(40));
        server.enqueue(current.clone()).await;
        let cancel = if running {
            let (_, cancel) = server.queue.lock().await.take().unwrap();
            server.transition(&current, "running", None).await.unwrap();
            Some(cancel)
        } else {
            None
        };
        let replacement = job("123456789abcdef0123456789abcdef0123456789a");
        server.enqueue(replacement.clone()).await;
        if let Some(cancel) = cancel {
            assert!(*cancel.borrow());
        }
        assert_eq!(
            server.queue.lock().await.pending[&current.key()].id,
            replacement.id
        );
        let dashboard = server.dashboard.lock().await;
        let summary = &dashboard.jobs[&current.id];
        assert_eq!(summary.status, "cancelled");
        assert_eq!(summary.reason.as_deref(), Some("superseded by 1234567"));
        let meta: Value = serde_json::from_slice(
            &std::fs::read(data.path().join("jobs").join(&current.id).join("meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["status"], "cancelled");
        assert_eq!(meta["reason"], "superseded by 1234567");
    }
}

#[tokio::test]
async fn same_head_coalescing_and_forced_reruns_do_not_cancel_running_metadata() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let current = job(&"a".repeat(40));
    server.enqueue(current.clone()).await;
    let (_, cancel) = server.queue.lock().await.take().unwrap();
    server.transition(&current, "running", None).await.unwrap();
    server.enqueue(job(current.head())).await;
    assert!(server.queue.lock().await.pending.is_empty());
    let mut forced = job(current.head());
    if let events::Kind::Review { force, .. } = &mut forced.kind {
        *force = true;
    }
    server.enqueue(forced).await;
    assert!(!*cancel.borrow());
    let dashboard = server.dashboard.lock().await;
    let summary = &dashboard.jobs[&current.id];
    assert_eq!(summary.status, "running");
    assert_eq!(summary.reason, None);
}

#[cfg(unix)]
#[tokio::test]
async fn supersede_kills_child_group_cancels_check_and_does_not_record_head() {
    let mock = MockServer::start().await;
    let scratch = tempfile::tempdir().unwrap();
    let script = scratch.path().join("slow.sh");
    let marker = scratch.path().join("started");
    let program = format!("sleep 600 &\necho $! > '{}'\nwait\n", marker.display());
    std::fs::write(&script, program).unwrap();
    let runner = runner::Runner {
        executable: "/bin/sh".into(),
        prefix: vec![script.display().to_string()],
    };
    let (data, server) = server(&mock, runner, true).await;
    let source = scratch.path().join("source");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    git(&source, &["config", "user.name", "test"]);
    std::fs::write(source.join("file"), "base").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-qm", "base"]);
    let head = crate::git::current_head(&source).await.unwrap();
    git(&source, &["update-ref", "refs/pull/7/head", &head]);
    let ws = crate::fsutil::ensure_dir(data.path(), Path::new("repos/owner/repo")).unwrap();
    git(
        &ws,
        &["clone", "--no-checkout", source.to_str().unwrap(), "."],
    );
    let mut current = job(&head);
    if let events::Kind::Review { pr, .. } = &mut current.kind {
        pr["base"]["sha"] = json!(head);
    }
    server
        .seen
        .lock()
        .await
        .observe(&current.repo, &[pr("previous")]);
    Mock::given(method("POST"))
        .and(path("/app/installations/9/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token": "cancel-token"})))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/check-runs"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 100})))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/owner/repo/check-runs/100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 100})))
        .expect(1)
        .mount(&mock)
        .await;
    let current_id = current.id.clone();
    server.enqueue(current).await;
    let (running, cancel) = server.queue.lock().await.take().unwrap();
    let server_copy = server.clone();
    let task = tokio::spawn(async move {
        runner::run(server_copy, &running, cancel).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !marker.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let pid: i32 = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    server.enqueue(job(&"c".repeat(40))).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(server.seen.lock().await.0[&1].heads[&7], "previous");
    let requests = mock.received_requests().await.unwrap();
    let check: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    assert_eq!(check["conclusion"], "cancelled");
    let meta: Value = serde_json::from_slice(
        &std::fs::read(data.path().join("jobs").join(&current_id).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(meta["status"], "cancelled");
    assert_eq!(meta["reason"], "superseded by ccccccc");
    #[cfg(target_os = "linux")]
    {
        // A killed descendant may briefly remain as a zombie awaiting its host reaper.
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok();
        assert!(state.is_none_or(|s| s.split(") ").nth(1).unwrap().starts_with('Z')));
    }
    #[cfg(not(target_os = "linux"))]
    assert!(nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err());
}

async fn administrator(server: &Server) -> (String, String) {
    server
        .dashboard
        .lock()
        .await
        .authorize("admin", 0, true, &server.settings.data_dir)
        .unwrap();
    let csrf = uuid::Uuid::new_v4().simple().to_string();
    let session = auth::Session {
        user: auth::User {
            login: "admin".into(),
            id: 0,
            avatar_url: "https://example.com/avatar".into(),
        },
        csrf: csrf.clone(),
        exp: crate::timeutil::now_unix() + 3600,
        kind: "session".into(),
        epoch: 0,
    };
    (
        format!(
            "{}={}",
            auth::SESSION,
            auth::sign(&server.session_key, &session)
        ),
        csrf,
    )
}

fn guidance_repo(dashboard: &mut dashboard::Dashboard) {
    dashboard.repos.insert(
        "owner/repo".into(),
        dashboard::RepoInfo {
            repo: events::Repo::parse(&repository(), 9).unwrap(),
            private: false,
            html_url: "https://github.com/owner/repo".into(),
            has_override: false,
            open_prs: None,
        },
    );
}

#[test]
fn repository_guidance_preferences_round_trip_old_settings() {
    let data = tempfile::tempdir().unwrap();
    crate::fsutil::write_atomic_in(
        data.path(),
        "settings.json",
        br#"{"repos":{"owner/repo":{"trigger":"auto","mode":"quick"}}}"#,
    )
    .unwrap();
    let mut prefs: dashboard::Preferences =
        serde_json::from_slice(&std::fs::read(data.path().join("settings.json")).unwrap()).unwrap();
    let old = &prefs.repos["owner/repo"];
    assert!(old.guidance.is_none() && old.notes.is_none());
    let repo = prefs.repos.get_mut("owner/repo").unwrap();
    repo.guidance = Some(crate::config::GuidanceMode::Skills);
    repo.notes = Some("operator focus".into());
    dashboard::write_preferences(data.path(), &prefs).unwrap();
    let roundtrip: dashboard::Preferences =
        serde_json::from_slice(&std::fs::read(data.path().join("settings.json")).unwrap()).unwrap();
    assert_eq!(
        roundtrip.repos["owner/repo"].guidance,
        Some(crate::config::GuidanceMode::Skills)
    );
    assert_eq!(
        roundtrip.repos["owner/repo"].notes.as_deref(),
        Some("operator focus")
    );
    assert_eq!(
        roundtrip.repos["owner/repo"].mode,
        Some(dashboard::Mode::Quick)
    );
}

#[tokio::test]
async fn repository_guidance_patch_validates_trims_and_resets() {
    let mock = MockServer::start().await;
    let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, csrf) = administrator(&server).await;
    guidance_repo(&mut *server.dashboard.lock().await);
    let mut events = server.events.subscribe();
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let target = format!("{url}/api/repos/owner/repo");
    assert_eq!(
        client
            .patch(&target)
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&json!({"guidance":"skills","notes":"x".repeat(8001)}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(
        !server
            .dashboard
            .lock()
            .await
            .preferences
            .repos
            .contains_key("owner/repo")
    );
    for (input, guidance, notes) in [
        (
            json!({"guidance":"skills","notes":"  inspect contracts  ","mode":"deep"}),
            Some(crate::config::GuidanceMode::Skills),
            Some("inspect contracts"),
        ),
        (
            json!({"notes":" \n "}),
            Some(crate::config::GuidanceMode::Skills),
            None,
        ),
        (json!({"guidance":null,"notes":null}), None, None),
    ] {
        assert_eq!(
            client
                .patch(&target)
                .header("Cookie", &cookie)
                .header("X-Revera-CSRF", &csrf)
                .json(&input)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(events.recv().await.unwrap().0, "repos");
        let prefs: dashboard::Preferences =
            serde_json::from_slice(&std::fs::read(data.path().join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(prefs.repos["owner/repo"].guidance, guidance);
        assert_eq!(prefs.repos["owner/repo"].notes.as_deref(), notes);
        let rows: Value = client
            .get(format!("{url}/api/repos"))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rows[0]["guidance"], json!(guidance));
        assert_eq!(rows[0]["has_notes"], notes.is_some());
        assert!(rows[0].get("notes").is_none());
    }
    assert_eq!(
        client
            .patch(&target)
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&json!({"guidance":"invalid"}))
            .send()
            .await
            .unwrap()
            .status(),
        422
    );
    // the whole-preferences save applies the same notes rules
    crate::redact::register("guidance-notes-secret-value");
    let settings = format!("{url}/api/settings/server");
    let mut preferences: Value = client
        .get(&settings)
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for (notes, status) in [
        (json!("x".repeat(8001)), 400),
        (json!("  key guidance-notes-secret-value  "), 200),
    ] {
        preferences["repos"]["owner/repo"] = json!({"notes": notes});
        assert_eq!(
            client
                .put(&settings)
                .header("Cookie", &cookie)
                .header("X-Revera-CSRF", &csrf)
                .json(&preferences)
                .send()
                .await
                .unwrap()
                .status(),
            status
        );
    }
    let saved = std::fs::read_to_string(data.path().join("settings.json")).unwrap();
    assert!(!saved.contains("guidance-notes-secret-value"), "{saved}");
    let prefs: dashboard::Preferences = serde_json::from_str(&saved).unwrap();
    let notes = prefs.repos["owner/repo"].notes.as_deref().unwrap();
    assert!(
        notes.starts_with("key ") && !notes.ends_with(' '),
        "{notes}"
    );
    // Partial PUT omitting admins and allowed_owners preserves saved values.
    {
        let mut d = server.dashboard.lock().await;
        d.preferences.admins = vec!["admin".into()];
        d.preferences.allowed_owners = vec!["owner".into()];
    }
    assert_eq!(
        client
            .put(&settings)
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&json!({"review_drafts": true}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let after: dashboard::Preferences =
        serde_json::from_str(&std::fs::read_to_string(data.path().join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(after.admins, vec!["admin"]);
    assert_eq!(after.allowed_owners, vec!["owner"]);
    assert!(after.review_drafts);
    task.abort();
}

#[tokio::test]
async fn guidance_preview_uses_default_tree_caches_skills_and_gates_file_reads() {
    let mock = MockServer::start().await;
    let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, _) = administrator(&server).await;
    guidance_repo(&mut *server.dashboard.lock().await);
    crate::fsutil::write_atomic_in(
        data.path(),
        "revera.yaml",
        format!("{CONFIG}review:\n  guidance: agents\n  notes: global focus\n").as_bytes(),
    )
    .unwrap();
    let tree_sha = "a".repeat(40);
    let agent_sha = "b".repeat(40);
    let skill_sha = "c".repeat(40);
    Mock::given(method("POST")).and(path("/app/installations/9/access_tokens"))
        .and(body_json(json!({"repository_ids":[1],"permissions":{"contents":"read","pull_requests":"read","metadata":"read"}})))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token":"guidance-read-token"}))).mount(&mock).await;
    let entry = |path: &str, sha: &str, size| json!({"path":path,"type":"blob","mode":"100644","sha":sha,"size":size});
    Mock::given(method("GET")).and(path("/repos/owner/repo/git/trees/main"))
        .and(wiremock::matchers::query_param("recursive", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sha":tree_sha,"truncated":true,"tree":[
            entry("AGENTS.md", &agent_sha, 38), entry("docs/CLAUDE.md", &agent_sha, 38),
            entry("node_modules/x/AGENTS.md", &agent_sha, 38), entry("secrets.key/AGENTS.md", &agent_sha, 38),
            entry(".agents/skills/rust/SKILL.md", &skill_sha, 100),
            entry(".agents/skills/id_rsa-secret/SKILL.md", &agent_sha, 100),
            entry("src/lib.rs", &agent_sha, 38)
        ]}))).expect(4).mount(&mock).await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/repo/git/blobs/{skill_sha}")))
        .and(header("Accept", "application/vnd.github.raw+json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "---\nname: rust\ndescription: >\n  Check Rust\n  invariants.\n---\nSkill body",
        ))
        .expect(1)
        .mount(&mock)
        .await;
    crate::redact::register("guidance-preview-secret");
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/repo/git/blobs/{agent_sha}")))
        .and(header("Accept", "application/vnd.github.raw+json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            "base guidance guidance-preview-secret\n{}",
            "é".repeat(140000)
        )))
        .expect(1)
        .mount(&mock)
        .await;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let target = format!("{url}/api/repos/owner/repo/guidance");
    assert_eq!(client.get(&target).send().await.unwrap().status(), 401);
    let first: Value = client
        .get(&target)
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first["tree"], tree_sha);
    assert_eq!(first["default_branch"], "main");
    assert_eq!(first["truncated_tree"], true);
    assert_eq!(first["global"]["guidance"], "agents");
    assert_eq!(first["global"]["notes_chars"], 12);
    assert_eq!(first["effective_guidance"], "agents");
    assert_eq!(first["files"].as_array().unwrap().len(), 2);
    assert_eq!(first["files_omitted"], 0);
    assert_eq!(first["skills"][0]["name"], "rust");
    assert_eq!(first["skills"][0]["description"], "Check Rust invariants.");
    assert_eq!(first["skills_omitted"], 0);
    server.dashboard.lock().await.preferences.repos.insert(
        "owner/repo".into(),
        dashboard::RepoPreference {
            guidance: Some(crate::config::GuidanceMode::Skills),
            notes: Some("repo focus".into()),
            ..Default::default()
        },
    );
    let second: Value = client
        .get(&target)
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(second["effective_guidance"], "skills");
    assert_eq!(second["repo"]["notes"], "repo focus");
    let response = client
        .get(format!("{target}/file?path=AGENTS.md"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    let body = response.text().await.unwrap();
    assert!(body.len() <= 256 * 1024);
    assert!(body.contains("base guidance") && !body.contains("guidance-preview-secret"));
    for path in [
        "src/lib.rs",
        "not-present/AGENTS.md",
        ".agents/skills/id_rsa-secret/SKILL.md",
    ] {
        assert_eq!(
            client
                .get(format!("{target}/file?path={path}"))
                .header("Cookie", &cookie)
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }
    task.abort();
}

#[tokio::test]
async fn guidance_preview_caps_skill_blob_requests() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, _) = administrator(&server).await;
    guidance_repo(&mut *server.dashboard.lock().await);
    Mock::given(method("POST"))
        .and(path("/app/installations/9/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token":"t"})))
        .mount(&mock)
        .await;
    let skill_sha = "c".repeat(40);
    let (big_sha, missing_sha) = ("d".repeat(40), "e".repeat(40));
    let mut tree: Vec<Value> = (0..170)
        .map(|i| {
            json!({"path": format!(".agents/skills/s{i:03}/SKILL.md"), "type":"blob",
            "mode":"100644", "sha": skill_sha, "size": 10})
        })
        .collect();
    // an oversized skill is never fetched and an unreadable one does not
    // fail the preview; both keep their directory-name entries
    tree.push(
        json!({"path": ".agents/skills/aaa-big/SKILL.md", "type":"blob",
        "mode":"100644", "sha": big_sha, "size": crate::guidance::MAX_BLOB_BYTES + 1}),
    );
    tree.push(
        json!({"path": ".agents/skills/aaa-missing/SKILL.md", "type":"blob",
        "mode":"100644", "sha": missing_sha, "size": 10}),
    );
    tree.extend((0..70).map(|i| {
        json!({"path": format!("d{i:03}/AGENTS.md"), "type":"blob",
        "mode":"100644", "sha": "f".repeat(40), "size": 10})
    }));
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/trees/main"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"sha":"a".repeat(40),"tree":tree})),
        )
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/repo/git/blobs/{skill_sha}")))
        .respond_with(ResponseTemplate::new(200).set_body_string("Skill body"))
        .expect(crate::guidance::MAX_SKILL_READS as u64 - 2)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/repo/git/blobs/{big_sha}")))
        .respond_with(ResponseTemplate::new(200).set_body_string("Big body"))
        .expect(0)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/repo/git/blobs/{missing_sha}")))
        .respond_with(ResponseTemplate::new(404))
        .mount(&mock)
        .await;
    let (url, task) = http(server.clone()).await;
    let preview: Value = reqwest::Client::new()
        .get(format!("{url}/api/repos/owner/repo/guidance"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let shown = preview["skills"].as_array().unwrap().len();
    assert!(shown > 0 && shown <= crate::guidance::MAX_SKILLS);
    assert_eq!(
        shown as u64 + preview["skills_omitted"].as_u64().unwrap(),
        172
    );
    assert_eq!(preview["skills"][0]["name"], "aaa-big");
    assert_eq!(preview["skills"][1]["name"], "aaa-missing");
    assert_eq!(preview["skills"][2]["name"], "s000");
    assert_eq!(preview["files"].as_array().unwrap().len(), 64);
    assert_eq!(preview["files_omitted"], 6);
    task.abort();
}

#[test]
fn session_sign_verify_and_tamper() {
    let key = [7; 32];
    let payload = json!({"kind": "session", "login": "admin", "exp": 1234567});
    let cookie = auth::sign(&key, &payload);
    assert_eq!(auth::verify::<Value>(&key, &cookie), Some(payload));
    assert!(auth::verify::<Value>(&[8; 32], &cookie).is_none());
    let mut tampered = cookie.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == '0' { '1' } else { '0' });
    assert!(auth::verify::<Value>(&key, &tampered).is_none());
    assert!(auth::verify::<Value>(&key, "invalid").is_none());
}

#[tokio::test]
async fn csrf_secrets_and_config_validation() {
    let mock = MockServer::start().await;
    let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let yaml =
        format!("{CONFIG}github:\n  token_env: CUSTOM_TOKEN\nweb_search:\n  enabled: true\n");
    crate::fsutil::write_atomic_in(data.path(), "revera.yaml", yaml.as_bytes()).unwrap();
    let (cookie, csrf) = administrator(&server).await;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let public: Value = client
        .get(format!("{url}/api/session"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(public["authenticated"], false);
    assert!(public.get("csrf").is_none());
    assert!(public.get("version").is_none());
    let session: Value = client
        .get(format!("{url}/api/session"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(session["authenticated"], true);
    assert_eq!(session["csrf"], csrf);
    assert_eq!(session["version"], env!("CARGO_PKG_VERSION"));
    let endpoint = format!("{url}/api/secrets/REVIEW_API_KEY");
    assert_eq!(
        client
            .put(&endpoint)
            .json(&json!({"value": "secret-value"}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .put(&endpoint)
            .header("Cookie", &cookie)
            .json(&json!({"value": "secret-value"}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let value = "dashboard-only-credential-value";
    let response = client
        .put(&endpoint)
        .header("Cookie", &cookie)
        .header("X-Revera-CSRF", &csrf)
        .json(&json!({"value": value}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains(value));
    let status: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        status,
        json!({"name": "REVIEW_API_KEY", "source": "dashboard",
            "environment": crate::config::env_is_set("REVIEW_API_KEY")})
    );
    let settings = client
        .get(format!("{url}/api/settings"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!settings.contains(value));
    assert!(settings.contains("referenced_env"));
    let settings: Value = serde_json::from_str(&settings).unwrap();
    let secrets = settings["secrets"].as_array().unwrap();
    assert!(secrets.contains(&status));
    let search_environment = crate::config::env_is_set("EXA_API_KEY");
    assert!(secrets.contains(&json!({
        "name": "EXA_API_KEY",
        "source": if search_environment { "environment" } else { "missing" },
        "environment": search_environment
    })));
    {
        let dashboard = server.dashboard.lock().await;
        for yaml in [
            "web_search:\n  enabled: false\n",
            "web_search:\n  enabled: true\n  api_key_env: CUSTOM_SEARCH_API_KEY\n",
        ] {
            assert!(
                dashboard
                    .secret_status(yaml)
                    .iter()
                    .all(|secret| secret["name"] != "EXA_API_KEY")
            );
        }
    }
    {
        // An interpolated `enabled` still lists the default web-search key.
        let mut dashboard = server.dashboard.lock().await;
        dashboard
            .secrets
            .insert("REVERA_TEST_SEARCH_ON".into(), "true".into());
        let status = dashboard.secret_status("web_search:\n  enabled: ${REVERA_TEST_SEARCH_ON}\n");
        dashboard.secrets.remove("REVERA_TEST_SEARCH_ON");
        assert!(status.iter().any(|secret| secret["name"] == "EXA_API_KEY"));
    }
    // Dangerous process environment variables must be rejected as dashboard secrets,
    // while legacy reserved entries already present in state are ignored at runtime
    // and can still be deleted via the API.
    let blocked_path = client
        .put(format!("{url}/api/secrets/PATH"))
        .header("Cookie", &cookie)
        .header("X-Revera-CSRF", &csrf)
        .json(&json!({"value": "dashboard-override-test-credential"}))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_path.status(), 422);
    {
        let mut dashboard = server.dashboard.lock().await;
        dashboard
            .secrets
            .insert("PATH".into(), "/attacker/bin".into());
        assert_ne!(dashboard.env("PATH").as_deref(), Some("/attacker/bin"));
        let child_env = runner::child_env_with_secrets(
            "GITHUB_TOKEN",
            "tok",
            &server.settings.data_dir,
            "o/r",
            &dashboard.secrets,
        );
        assert!(!child_env.iter().any(|(k, _)| k == "PATH"));
    }
    let deleted_legacy = client
        .delete(format!("{url}/api/secrets/PATH"))
        .header("Cookie", &cookie)
        .header("X-Revera-CSRF", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted_legacy.status(), 200);
    assert!(!server.dashboard.lock().await.secrets.contains_key("PATH"));
    // Use an existing non-blank non-reserved variable to cover both sources without
    // mutating the process environment while other tests are running.
    assert!(crate::config::env_is_set("CARGO_PKG_NAME"));
    let override_endpoint = format!("{url}/api/secrets/CARGO_PKG_NAME");
    let override_status: Value = client
        .put(&override_endpoint)
        .header("Cookie", &cookie)
        .header("X-Revera-CSRF", &csrf)
        .json(&json!({"value": "dashboard-override-test-credential"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        override_status,
        json!({"name": "CARGO_PKG_NAME", "source": "dashboard", "environment": true})
    );
    assert!(
        server
            .dashboard
            .lock()
            .await
            .secret_status(&yaml)
            .contains(&override_status)
    );
    let removed: Value = client
        .delete(&override_endpoint)
        .header("Cookie", &cookie)
        .header("X-Revera-CSRF", &csrf)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        removed,
        json!({"name": "CARGO_PKG_NAME", "source": "environment", "environment": true})
    );
    for name in [
        "BAD-NAME",
        "1BAD",
        "GITHUB_TOKEN",
        "ACTIONS_RUNTIME_TOKEN",
        "CUSTOM_TOKEN",
        "LD_PRELOAD",
        "GIT_SSH_COMMAND",
        "HTTPS_PROXY",
        "SSH_AUTH_SOCK",
    ] {
        let response = client
            .put(format!("{url}/api/secrets/{name}"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&json!({"value": value}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 422, "{name}");
        assert!(!response.text().await.unwrap().contains(value));
    }
    for bad in [
        "unknown: true",
        &yaml.replace("https://api.example.com", "http://evil.example.com"),
    ] {
        let response = client
            .put(format!("{url}/api/settings/config"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&json!({"yaml": bad}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 422);
        assert!(response.json::<Value>().await.unwrap()["error"].is_string());
        assert_eq!(std::fs::read_to_string(&server.config).unwrap(), yaml);
    }
    assert_eq!(
        client
            .put(format!("{url}/api/settings/config"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&json!({"yaml": yaml}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in ["secrets.json", "session-key"] {
            assert_eq!(
                std::fs::metadata(data.path().join(file))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
    task.abort();
}

#[test]
fn dashboard_secrets_override_inherited_child_environment() {
    let secrets = [("REVIEW_API_KEY".into(), "dashboard-value".into())]
        .into_iter()
        .collect();
    let env = runner::child_env_with_secrets(
        "CUSTOM_TOKEN",
        "job-token",
        Path::new("/data"),
        "owner/repo",
        &secrets,
    );
    let output = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s' \"$REVIEW_API_KEY\"")
        .env("REVIEW_API_KEY", "environment-value")
        .envs(env)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"dashboard-value");
}

#[tokio::test]
async fn bootstrap_admin_requires_setup_cookie_and_is_consumed_once() {
    let mock = MockServer::start().await;
    let (data, server) = server(&mock, runner::Runner::current().unwrap(), false).await;
    let token = server.setup.lock().await.token.clone().unwrap();
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{url}/setup?token={token}"))
        .send()
        .await
        .unwrap();
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("Cookie", cookie.parse().unwrap());
    assert!(auth::bootstrap(&server, &headers));
    assert!(!auth::bootstrap(&server, &axum::http::HeaderMap::new()));
    let mut dashboard = server.dashboard.lock().await;
    assert!(
        dashboard
            .authorize("intruder", 2, false, data.path())
            .is_err()
    );
    dashboard
        .authorize(
            "first-admin",
            1,
            auth::bootstrap(&server, &headers),
            data.path(),
        )
        .unwrap();
    assert_eq!(dashboard.preferences.admins, ["first-admin"]);
    assert_eq!(dashboard.preferences.admin_accounts["first-admin"], 1);
    assert!(
        dashboard
            .authorize("intruder", 2, true, data.path())
            .is_err()
    );
    dashboard.preferences.admins.clear();
    assert!(
        dashboard
            .authorize("intruder", 2, true, data.path())
            .is_err()
    );
    task.abort();
}

#[tokio::test]
async fn oauth_sign_in_rejects_non_admin_and_discards_user_token() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let login = client
        .get(format!("{url}/auth/login"))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 303);
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let value = cookie.split_once('=').unwrap().1;
    let state: Value = auth::verify(&server.session_key, value).unwrap();
    let token = format!("opaque-user-secret-{}", uuid::Uuid::new_v4().simple());
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token": token})))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "login": "intruder", "id": 1, "avatar_url": "https://example.com/avatar"
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let response = client
        .get(format!(
            "{url}/auth/callback?code=abc&state={}",
            state["nonce"].as_str().unwrap()
        ))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    assert!(server.dashboard.lock().await.preferences.admins.is_empty());
    assert_eq!(crate::redact::text(&token), token);
    task.abort();
}

#[tokio::test]
async fn oauth_sign_in_does_not_wait_for_a_running_reconcile() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    {
        let mut dashboard = server.dashboard.lock().await;
        dashboard.preferences.admins = vec!["admin".into()];
        dashboard.installations = 1;
    }
    let reconcile = server.reconcile_request.subscribe();
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let login = client
        .get(format!("{url}/auth/login"))
        .send()
        .await
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let state: Value =
        auth::verify(&server.session_key, cookie.split_once('=').unwrap().1).unwrap();
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"access_token": "user-token-value"})),
        )
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "login": "admin", "id": 1, "avatar_url": "https://example.com/avatar"
        })))
        .mount(&mock)
        .await;
    // A slow reconcile pass holds this lock for its whole duration.
    let held = server.reconcile_lock.lock().await;
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client
            .get(format!(
                "{url}/auth/callback?code=abc&state={}",
                state["nonce"].as_str().unwrap()
            ))
            .header("Cookie", &cookie)
            .send(),
    )
    .await
    .expect("sign-in must not wait for the reconcile lock")
    .unwrap();
    drop(held);
    assert_eq!(response.status(), 303);
    assert_eq!(
        response.headers()["location"],
        format!("{}/", server.settings.public_url)
    );
    assert!(response.headers().get_all("set-cookie").iter().any(|c| {
        c.to_str()
            .unwrap()
            .starts_with(&format!("{}=", auth::SESSION))
    }));
    assert!(
        reconcile.has_changed().unwrap(),
        "sign-in requests a background refresh"
    );
    task.abort();
}

#[tokio::test]
async fn first_sign_ins_share_one_refresh_and_go_to_the_install_page() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    server.dashboard.lock().await.preferences.admins = vec!["admin".into()];
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"access_token": "user-token-value"})),
        )
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "login": "admin", "id": 1, "avatar_url": "https://example.com/avatar"
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([]))
                .set_delay(std::time::Duration::from_millis(300)),
        )
        .expect(1)
        .mount(&mock)
        .await;
    let mut sign_ins = Vec::new();
    for _ in 0..2 {
        let login = client
            .get(format!("{url}/auth/login"))
            .send()
            .await
            .unwrap();
        let cookie = login.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let state: Value =
            auth::verify(&server.session_key, cookie.split_once('=').unwrap().1).unwrap();
        let request = client
            .get(format!(
                "{url}/auth/callback?code=abc&state={}",
                state["nonce"].as_str().unwrap()
            ))
            .header("Cookie", cookie);
        sign_ins.push(tokio::spawn(request.send()));
    }
    for sign_in in sign_ins {
        let response = sign_in.await.unwrap().unwrap();
        assert_eq!(response.status(), 303);
        assert_eq!(
            response.headers()["location"],
            "https://github.com/apps/revera-test/installations/new"
        );
    }
    task.abort();
}

#[tokio::test]
async fn job_metadata_lifecycle_and_pruning() {
    let mock = MockServer::start().await;
    let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let current = job("head");
    server.enqueue(current.clone()).await;
    let meta = data.path().join("jobs").join(&current.id).join("meta.json");
    let read = || serde_json::from_slice::<Value>(&std::fs::read(&meta).unwrap()).unwrap();
    assert_eq!(read()["status"], "queued");
    server.transition(&current, "running", None).await.unwrap();
    assert_eq!(read()["status"], "running");
    assert!(read()["started_at"].is_string());
    server.transition(&current, "complete", None).await.unwrap();
    assert_eq!(read()["status"], "complete");
    assert!(read()["duration_ms"].is_u64());
    server.queue.lock().await.pending.remove(&current.key());
    for n in 0..500 {
        let mut summary = dashboard::JobSummary::queued(&job("head"));
        summary.id = format!("prune-{n}");
        summary.set_state("complete", None);
        server.update_job(summary).await.unwrap();
    }
    server.prune_jobs().await.unwrap();
    assert_eq!(server.dashboard.lock().await.jobs.len(), 500);
    assert_eq!(
        std::fs::read_dir(data.path().join("jobs")).unwrap().count(),
        500
    );
    assert!(!meta.exists());
}

#[tokio::test]
async fn disabled_repository_suppresses_webhook_and_reconcile_jobs() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    server.dashboard.lock().await.preferences.repos.insert(
        "owner/repo".into(),
        dashboard::RepoPreference {
            trigger: Some(dashboard::Trigger::Off),
            mode: None,
            fixes: None,
            ..Default::default()
        },
    );
    let (url, task) = http(server.clone()).await;
    let payload = json!({"installation": {"id": 9, "node_id": "installation-node"},
        "repository": repository(), "number": 7, "action": "synchronize",
        "pull_request": pr("later")});
    let body = serde_json::to_vec(&payload).unwrap();
    let response = reqwest::Client::new()
        .post(format!("{url}/webhook"))
        .header("X-GitHub-Event", "pull_request")
        .header(
            "X-Hub-Signature-256",
            signature(&test_app().webhook_secret, &body),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    assert!(server.queue.lock().await.pending.is_empty());
    server
        .seen
        .lock()
        .await
        .observe(&job("old").repo, &[pr("old")]);
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 9, "account": {"login": "owner"}}
        ])))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/app/installations/9/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token": "reconcile-token"})))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"repositories": [repository()]})),
        )
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([pr("later")])))
        .mount(&mock)
        .await;
    reconcile::once(&server).await.unwrap();
    assert!(server.queue.lock().await.pending.is_empty());
    assert!(server.dashboard.lock().await.jobs.is_empty());
    task.abort();
}

#[tokio::test]
async fn sse_job_event_and_reserved_spa_paths() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, _) = administrator(&server).await;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    for path in [
        "/api/missing",
        "/auth/missing",
        "/webhook/missing",
        "/healthz/missing",
    ] {
        assert_eq!(
            client
                .get(format!("{url}{path}"))
                .header("Cookie", &cookie)
                .send()
                .await
                .unwrap()
                .status(),
            404,
            "{path}"
        );
    }
    assert_eq!(
        client
            .get(format!("{url}/reviews/example"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let request = client
        .get(format!("{url}/api/events"))
        .header("Cookie", &cookie);
    let response = tokio::spawn(async move { request.send().await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while server.events.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let current = job("head");
    server.enqueue(current.clone()).await;
    let mut response = response.await.unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let chunk = tokio::time::timeout(std::time::Duration::from_secs(5), response.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = String::from_utf8(chunk.to_vec()).unwrap();
    assert!(text.contains("event: job"));
    assert!(text.contains(&current.id));
    assert!(text.contains("\"status\":\"queued\""));
    task.abort();
}

fn job_metadata(data: &Path, job: &events::Job) -> Value {
    let path = data.join("jobs").join(&job.id).join("meta.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn removal_cancels_pending_and_running_job_metadata() {
    for installation in [false, true] {
        let mock = MockServer::start().await;
        let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
        let running = job("head");
        server.enqueue(running.clone()).await;
        let (_, cancel) = server.queue.lock().await.take().unwrap();
        server.transition(&running, "running", None).await.unwrap();
        let pending = events::Job::new(running.repo.clone(), events::Kind::Index, "manual");
        server.enqueue(pending.clone()).await;
        let mut other = job("other-head");
        other.repo.id = 2;
        other.repo.installation = Some(10);
        other.repo.full_name = "owner/other".into();
        server.enqueue(other.clone()).await;
        let event = if installation {
            events::Event::RemoveInstallation(9)
        } else {
            events::Event::RemoveRepos(vec![running.repo.clone()])
        };
        server.handle(&test_app(), event).await.unwrap();
        assert!(*cancel.borrow());
        for job in [&running, &pending] {
            let meta = job_metadata(data.path(), job);
            assert_eq!(meta["status"], "cancelled");
            assert_eq!(meta["reason"], "repository removed");
            assert!(meta["finished_at"].is_string());
        }
        assert_eq!(job_metadata(data.path(), &other)["status"], "queued");
        assert!(matches!(
            server.queue.lock().await.pending[&(1, 0, Installed)].kind,
            events::Kind::Remove
        ));
        // A runner that was already finishing must not overwrite cancellation.
        server.transition(&running, "complete", None).await.unwrap();
        assert_eq!(job_metadata(data.path(), &running)["status"], "cancelled");
    }
}

#[tokio::test]
async fn shutdown_cancels_pending_and_running_job_metadata() {
    let mock = MockServer::start().await;
    let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let running = job("head");
    server.enqueue(running.clone()).await;
    let (_, cancel) = server.queue.lock().await.take().unwrap();
    server.transition(&running, "running", None).await.unwrap();
    let pending = events::Job::new(running.repo.clone(), events::Kind::Index, "manual");
    server.enqueue(pending.clone()).await;
    server.cancel_jobs().await.unwrap();
    assert!(*cancel.borrow());
    assert!(server.queue.lock().await.pending.is_empty());
    for job in [&running, &pending] {
        let meta = job_metadata(data.path(), job);
        assert_eq!(meta["status"], "cancelled");
        assert_eq!(meta["reason"], "server shutting down");
        assert!(meta["finished_at"].is_string());
    }
    server.transition(&running, "running", None).await.unwrap();
    server
        .transition(&running, "failed", Some("late failure".into()))
        .await
        .unwrap();
    assert_eq!(job_metadata(data.path(), &running)["status"], "cancelled");
    assert_eq!(
        job_metadata(data.path(), &running)["reason"],
        "server shutting down"
    );
}

#[tokio::test]
async fn setup_stage_requires_active_retrieval_keys() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    administrator(&server).await;
    {
        let mut dashboard = server.dashboard.lock().await;
        dashboard.installations = 1;
        dashboard
            .secrets
            .insert("REVIEW_API_KEY".into(), "stage-model-key".into());
    }
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let retrieval = "vera:
  enabled: true
  backend: api
  embedding:
    base_url: https://embedding.example.com/v1
    model: embedding-model
    api_key_env: SERVER_STAGE_EMBED_KEY
  reranker:
    base_url: https://reranker.example.com/v1
    model: reranker-model
    api_key_env: SERVER_STAGE_RERANK_KEY
";
    for (backend, enabled, embedding, reranker, expected) in [
        ("api", true, None, None, "configure"),
        ("api", true, Some("embedding-key"), None, "configure"),
        ("api", true, Some("embedding-key"), Some("   "), "configure"),
        (
            "api",
            true,
            Some("embedding-key"),
            Some("reranker-key"),
            "done",
        ),
        ("local", true, None, Some("reranker-key"), "done"),
        ("local", true, None, None, "configure"),
        ("api", false, None, None, "done"),
    ] {
        let retrieval = retrieval
            .replace("backend: api", &format!("backend: {backend}"))
            .replace("enabled: true", &format!("enabled: {enabled}"));
        let yaml = format!("{CONFIG}{retrieval}");
        crate::fsutil::write_output(&server.settings.data_dir, &server.config, yaml.as_bytes())
            .unwrap();
        let mut dashboard = server.dashboard.lock().await;
        for (name, value) in [
            ("SERVER_STAGE_EMBED_KEY", embedding),
            ("SERVER_STAGE_RERANK_KEY", reranker),
        ] {
            dashboard.secrets.remove(name);
            if let Some(value) = value {
                dashboard.secrets.insert(name.into(), value.into());
            }
        }
        dashboard
            .sync_health(&server.settings.data_dir, Some(&yaml), &server.session_key)
            .unwrap();
        for role in ["investigator", "validator", "embedding"] {
            dashboard.health.insert(role.into(), json!({"ok": true}));
        }
        drop(dashboard);
        let session: Value = client
            .get(format!("{url}/api/session"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(session["setup"]["stage"], expected, "{backend}/{enabled}");
    }
    task.abort();
}

#[tokio::test]
async fn model_presets_select_reviews_tests_and_the_server_default() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, csrf) = administrator(&server).await;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let send = async |method: &str, route: &str, body: Value| {
        let response = client
            .request(method.parse().unwrap(), format!("{url}{route}"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json::<Value>().await.unwrap_or_default())
    };
    let yaml = format!(
        "{CONFIG}model_presets:\n  strong:\n    investigator:\n      protocol: openai-chat\n      base_url: {}/v1\n      api_key_env: STRONG_PRESET_KEY\n      model: strong-model\nvera:\n  enabled: false\n",
        mock.uri()
    );
    let secret = json!({"value": "primary-preset-secret"});
    assert_eq!(
        send("PUT", "/api/secrets/REVIEW_API_KEY", secret).await.0,
        200
    );
    // Saving checks every preset, so a missing key is found before a review needs it.
    let (status, body) = send("PUT", "/api/settings/config", json!({"yaml": yaml})).await;
    assert_eq!(status, 422);
    assert!(body.to_string().contains("strong"), "{body}");
    let secret = json!({"value": "strong-preset-secret"});
    assert_eq!(
        send("PUT", "/api/secrets/STRONG_PRESET_KEY", secret)
            .await
            .0,
        200
    );
    assert_eq!(
        send("PUT", "/api/settings/config", json!({"yaml": yaml}))
            .await
            .0,
        200
    );
    assert_eq!(
        send("GET", "/api/model-presets", json!({})).await.1,
        json!({"presets": ["strong", "primary"], "default": "primary", "repos": {}})
    );

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("Authorization", "Bearer strong-preset-secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "OK"}}]
        })))
        .expect(2)
        .mount(&mock)
        .await;
    let test = json!({"role": "investigator", "preset": "strong"});
    // Testing a preset that reviews don't use by default leaves health alone.
    assert_eq!(
        send("POST", "/api/settings/test", test.clone()).await.1["ok"],
        true
    );
    assert!(server.dashboard.lock().await.health.is_empty());
    // Embeddings are shared by every preset, so their health is always recorded.
    let embedding = json!({"role": "embedding", "preset": "strong"});
    send("POST", "/api/settings/test", embedding).await;
    assert!(
        server
            .dashboard
            .lock()
            .await
            .health
            .contains_key("embedding")
    );
    // A review records the preset it ran with.
    let preset = async |requested: Option<&str>, server_config: bool| {
        let mut job = job("preset-head");
        job.preset = requested.map(Into::into);
        let config = {
            let mut dashboard = server.dashboard.lock().await;
            let summary = dashboard::JobSummary::queued(&job);
            dashboard.jobs.insert(job.id.clone(), summary);
            dashboard.parse(&yaml).unwrap()
        };
        let selected = runner::review_preset(&server, &job, &config, server_config).await;
        let recorded = server.dashboard.lock().await.jobs[&job.id].preset.clone();
        if let Ok(selected) = &selected {
            assert_eq!(selected, &recorded);
        }
        selected.ok()
    };
    let unknown = json!({"default_preset": "missing"});
    assert_eq!(send("PUT", "/api/settings/server", unknown).await.0, 422);
    let default = json!({"default_preset": "strong"});
    // Without a default, reviews record that they ran with the primary models.
    assert_eq!(preset(None, true).await, Some(Some("primary".into())));
    assert_eq!(send("PUT", "/api/settings/server", default).await.0, 200);
    // Earlier connection tests say nothing about the new default.
    assert!(server.dashboard.lock().await.health.is_empty());
    assert_eq!(send("POST", "/api/settings/test", test).await.1["ok"], true);
    assert_eq!(
        server.dashboard.lock().await.health["investigator"]["model"],
        "strong-model"
    );
    // Clients that don't know about presets must not reset the default.
    assert_eq!(
        send(
            "PUT",
            "/api/settings/server",
            json!({"review_drafts": true})
        )
        .await
        .0,
        200
    );

    assert_eq!(preset(None, true).await, Some(Some("strong".into())));
    assert_eq!(preset(None, false).await, Some(None));
    // A repository's own preset replaces the default, but not a requested one.
    server.dashboard.lock().await.repos.insert(
        "owner/repo".into(),
        dashboard::RepoInfo {
            repo: events::Repo::parse(&repository(), 9).unwrap(),
            private: false,
            has_override: false,
            html_url: String::new(),
            open_prs: None,
        },
    );
    let one = "/api/repos/owner/repo";
    let missing = json!({"preset": "missing"});
    assert_eq!(send("PATCH", one, missing).await.0, 422);
    let own = json!({"preset": "primary"});
    assert_eq!(send("PATCH", one, own).await.0, 200);
    assert_eq!(preset(None, true).await, Some(Some("primary".into())));
    assert_eq!(
        preset(Some("strong"), true).await,
        Some(Some("strong".into()))
    );
    assert_eq!(preset(None, false).await, Some(None));
    assert_eq!(
        send("GET", "/api/model-presets", json!({})).await.1["repos"],
        json!({"owner/repo": "primary"})
    );
    assert_eq!(
        send("GET", "/api/repos", json!({})).await.1[0]["preset_override"],
        "primary"
    );
    let inherit = json!({"repos": ["owner/repo"], "preset": null});
    assert_eq!(send("PATCH", "/api/repos", inherit).await.0, 200);
    assert_eq!(preset(None, true).await, Some(Some("strong".into())));
    assert_eq!(
        preset(Some("primary"), true).await,
        Some(Some("primary".into()))
    );
    assert_eq!(preset(Some("missing"), true).await, None);
    assert_eq!(
        send(
            "POST",
            "/api/external/reviews",
            json!({"url": "https://github.com/a/b/pull/1", "preset": "missing"})
        )
        .await
        .0,
        422
    );
    // `models` gets the same trust check while a preset is the default.
    let insecure = yaml.replace("https://api.example.com", "http://api.example.com");
    assert_ne!(insecure, yaml);
    let insecure = json!({"yaml": insecure});
    assert_eq!(send("PUT", "/api/settings/config", insecure).await.0, 422);
    // Removing a preset from the configuration falls back to `models`, also for a
    // repository that had chosen it.
    let own = json!({"preset": "strong"});
    assert_eq!(send("PATCH", one, own).await.0, 200);
    let bare = format!("{CONFIG}vera:\n  enabled: false\n");
    assert_eq!(
        send("PUT", "/api/settings/config", json!({"yaml": bare}))
            .await
            .0,
        200
    );
    assert_eq!(
        send("GET", "/api/model-presets", json!({})).await.1,
        json!({"presets": [], "default": "primary", "repos": {}})
    );
    task.abort();
}

#[tokio::test]
async fn fallback_probes_select_routes_without_affecting_primary_health_or_setup() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, csrf) = administrator(&server).await;
    server.dashboard.lock().await.installations = 1;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let yaml = format!(
        "{CONFIG}    fallback:\n      - protocol: openai-chat\n        base_url: {}/v1\n        api_key_env: FALLBACK_PROBE_KEY\n        model: backup-model\nvera:\n  enabled: false\n",
        mock.uri()
    );
    for (route, body) in [
        (
            "/api/secrets/REVIEW_API_KEY",
            json!({"value": "primary-probe-secret"}),
        ),
        (
            "/api/secrets/FALLBACK_PROBE_KEY",
            json!({"value": "fallback-probe-secret"}),
        ),
        ("/api/settings/config", json!({"yaml": yaml})),
    ] {
        assert_eq!(
            client
                .put(format!("{url}{route}"))
                .header("Cookie", &cookie)
                .header("X-Revera-CSRF", &csrf)
                .json(&body)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("Authorization", "Bearer fallback-probe-secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "OK"}}]
        })))
        .expect(2)
        .mount(&mock)
        .await;
    for role in ["investigator", "validator"] {
        let response = client
            .post(format!("{url}/api/settings/test"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&json!({"role": role, "fallback": 0}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let result: Value = response.json().await.unwrap();
        assert_eq!(result["ok"], true);
        assert!(server.dashboard.lock().await.health.is_empty());
        let session: Value = client
            .get(format!("{url}/api/session"))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(session["setup"]["stage"], "configure");
    }
    for input in [
        json!({"role": "investigator", "fallback": 1}),
        json!({"role": "embedding", "fallback": 0}),
        json!({"role": "other", "fallback": 0}),
    ] {
        assert_eq!(
            client
                .post(format!("{url}/api/settings/test"))
                .header("Cookie", &cookie)
                .header("X-Revera-CSRF", &csrf)
                .json(&input)
                .send()
                .await
                .unwrap()
                .status(),
            422
        );
    }
    let requests = mock.received_requests().await.unwrap();
    assert!(requests.iter().all(|request| {
        serde_json::from_slice::<Value>(&request.body).unwrap()["model"] == "backup-model"
    }));
    mock.reset().await;
    let explicit = yaml.replace(
        "vera:\n",
        &format!(
            "  validator:\n    protocol: openai-chat\n    base_url: https://api.example.com/v1\n    api_key_env: REVIEW_API_KEY\n    model: validator-model\n    fallback:\n      - protocol: openai-chat\n        base_url: {}/validator/v1\n        api_key_env: FALLBACK_PROBE_KEY\n        model: validator-backup\nvera:\n",
            mock.uri()
        ),
    );
    assert_eq!(
        client
            .put(format!("{url}/api/settings/config"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&json!({"yaml": explicit}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    Mock::given(method("POST"))
        .and(path("/validator/v1/chat/completions"))
        .and(header("Authorization", "Bearer fallback-probe-secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "OK"}}]
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let result: Value = client
        .post(format!("{url}/api/settings/test"))
        .header("Cookie", &cookie)
        .header("X-Revera-CSRF", &csrf)
        .json(&json!({"role": "validator", "fallback": 0}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["ok"], true);
    assert!(server.dashboard.lock().await.health.is_empty());
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&requests[0].body).unwrap()["model"],
        "validator-backup"
    );
    // Unavailable optional fallbacks must not prevent setup after the primaries passed.
    client
        .delete(format!("{url}/api/secrets/FALLBACK_PROBE_KEY"))
        .header("Cookie", &cookie)
        .header("X-Revera-CSRF", &csrf)
        .send()
        .await
        .unwrap();
    let mut dashboard = server.dashboard.lock().await;
    for role in ["investigator", "validator"] {
        dashboard.health.insert(role.into(), json!({"ok": true}));
    }
    drop(dashboard);
    let result: Value = client
        .post(format!("{url}/api/settings/test"))
        .header("Cookie", &cookie)
        .header("X-Revera-CSRF", &csrf)
        .json(&json!({"role": "validator", "fallback": 0}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["ok"], false);
    assert!(!result.to_string().contains("fallback-probe-secret"));
    let session: Value = client
        .get(format!("{url}/api/session"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(session["setup"]["stage"], "done");
    assert_eq!(server.dashboard.lock().await.health.len(), 2);
    task.abort();
}

#[tokio::test]
async fn provider_probe_labels_inheritance_and_cache_invalidation() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, csrf) = administrator(&server).await;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let yaml = CONFIG.replace("https://api.example.com/v1", &format!("{}/v1", mock.uri()));
    for (route_path, body) in [
        (
            "/api/secrets/REVIEW_API_KEY",
            json!({"value": "wiremock-probe-key"}),
        ),
        ("/api/settings/config", json!({"yaml": yaml})),
    ] {
        assert_eq!(
            client
                .put(format!("{url}{route_path}"))
                .header("Cookie", &cookie)
                .header("X-Revera-CSRF", &csrf)
                .json(&body)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("Authorization", "Bearer wiremock-probe-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "OK"}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1}
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let request = || {
        client
            .post(format!("{url}/api/settings/test"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .json(&json!({"role": "investigator"}))
    };
    let result: Value = request().send().await.unwrap().json().await.unwrap();
    assert_eq!(result["ok"], true);
    assert!(result["latency_ms"].is_u64());
    assert!(result.get("error").is_none());
    let overview: Value = client
        .get(format!("{url}/api/overview"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for health in overview["health"]["models"].as_array().unwrap() {
        assert_eq!(health["model"], "test-model");
        assert_eq!(health["ok"], true);
        assert!(health["checked_at"].is_string());
    }
    mock.reset().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"message": "wiremock-probe-key is invalid"}
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let failure = request().send().await.unwrap().text().await.unwrap();
    assert!(!failure.contains("wiremock-probe-key"));
    assert_eq!(
        serde_json::from_str::<Value>(&failure).unwrap()["ok"],
        false
    );
    assert_eq!(
        server.dashboard.lock().await.health["investigator"]["model"],
        "test-model"
    );
    assert_eq!(
        server.dashboard.lock().await.health["validator"]["ok"],
        false
    );
    mock.reset().await;
    // Both kinds of change must invalidate a probe that is already on the wire.
    for (route_path, body) in [
        (
            "/api/settings/config",
            json!({"yaml": format!("{yaml}# changed during the probe\n")}),
        ),
        (
            "/api/secrets/REVIEW_API_KEY",
            json!({"value": "replacement-probe-key"}),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_secs(1))
                    .set_body_json(json!({
                        "choices": [{"message": {"role": "assistant", "content": "OK"}}]
                    })),
            )
            .expect(1)
            .mount(&mock)
            .await;
        let outgoing = request();
        let probe = tokio::spawn(async move { outgoing.send().await.unwrap() });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while mock.received_requests().await.unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            client
                .put(format!("{url}{route_path}"))
                .header("Cookie", &cookie)
                .header("X-Revera-CSRF", &csrf)
                .json(&body)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert!(server.dashboard.lock().await.health.is_empty());
        let response: Value = probe.await.unwrap().json().await.unwrap();
        assert_eq!(response["ok"], true);
        assert!(server.dashboard.lock().await.health.is_empty());
        let persisted: Value =
            dashboard::read_json(&server.settings.data_dir, "health.json").unwrap();
        assert_eq!(persisted["models"], json!({}));
        mock.reset().await;
    }
    assert_eq!(
        client
            .delete(format!("{url}/api/secrets/REVIEW_API_KEY"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", &csrf)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let failure: Value = request().send().await.unwrap().json().await.unwrap();
    assert_eq!(failure["ok"], false);
    assert_eq!(
        server.dashboard.lock().await.health["investigator"]["model"],
        "test-model"
    );
    assert!(mock.received_requests().await.unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn job_api_omits_absent_optional_fields_and_state_blob() {
    let mock = MockServer::start().await;
    let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, _) = administrator(&server).await;
    let current = events::Job::new(job("head").repo, events::Kind::Index, "manual");
    server.enqueue(current.clone()).await;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let endpoint = format!("{url}/api/jobs/{}", current.id);
    let result: Value = client
        .get(&endpoint)
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for field in [
        "pr",
        "title",
        "author",
        "head_sha",
        "reason",
        "started_at",
        "finished_at",
        "duration_ms",
        "tokens",
        "check_run_url",
        "pr_url",
    ] {
        assert!(result["job"].get(field).is_none(), "{field}");
    }
    for field in ["summary_markdown", "timing", "ledger"] {
        assert!(result.get(field).is_none(), "{field}");
    }
    let report = json!({"plan": {"summary_markdown": "hello<!-- revera-state:private -->"},
        "findings": [{"severity": "low", "file": "file.rs", "title": "Finding",
            "validation_status": "accepted"}]});
    let dir = dashboard::job_dir(data.path(), &current.id).unwrap();
    crate::fsutil::write_atomic_in(&dir, "report.json", &serde_json::to_vec(&report).unwrap())
        .unwrap();
    let result: Value = client
        .get(&endpoint)
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["summary_markdown"], "hello");
    assert!(result["findings"][0].get("line").is_none());
    assert!(result["findings"][0].get("body").is_none());
    assert!(!result.to_string().contains("revera-state"));
    let jobs: Value = client
        .get(format!("{url}/api/jobs"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(jobs.get("next").is_none());
    task.abort();
}

#[tokio::test]
async fn concurrent_logouts_persist_every_revocation_and_failed_writes_change_nothing() {
    let mock = MockServer::start().await;
    let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (admin, admin_csrf) = administrator(&server).await;
    server
        .dashboard
        .lock()
        .await
        .preferences
        .admins
        .push("second".into());
    let second_csrf = "second-csrf".to_string();
    let second = format!(
        "{}={}",
        auth::SESSION,
        auth::sign(
            &server.session_key,
            &auth::Session {
                user: auth::User {
                    login: "Second".into(),
                    id: 0,
                    avatar_url: String::new(),
                },
                csrf: second_csrf.clone(),
                exp: crate::timeutil::now_unix() + 3600,
                kind: "session".into(),
                epoch: 0,
            },
        )
    );
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let logout = |cookie: String, csrf: String| {
        let request = client
            .post(format!("{url}/api/logout"))
            .header("Cookie", cookie)
            .header("X-Revera-CSRF", csrf);
        async move { request.send().await.unwrap().status() }
    };
    let (first, other) = tokio::join!(
        logout(admin.clone(), admin_csrf.clone()),
        logout(second.clone(), second_csrf.clone())
    );
    assert_eq!(first, 200);
    assert_eq!(other, 200);
    let persisted = auth::load_session_epochs(data.path()).unwrap();
    assert_eq!(persisted["admin"].epoch, 1);
    assert_eq!(persisted["second"].epoch, 1);
    assert_eq!(auth::min_session_epoch(&server, &user("admin", 0)), 1);
    assert_eq!(auth::min_session_epoch(&server, &user("second", 0)), 1);

    // A write that cannot complete must leave the live revocation map as it was.
    let (fresh, fresh_csrf) = {
        let session = auth::Session {
            user: auth::User {
                login: "admin".into(),
                id: 0,
                avatar_url: String::new(),
            },
            csrf: "fresh-csrf".into(),
            exp: crate::timeutil::now_unix() + 3600,
            kind: "session".into(),
            epoch: 1,
        };
        (
            format!(
                "{}={}",
                auth::SESSION,
                auth::sign(&server.session_key, &session)
            ),
            session.csrf,
        )
    };
    std::fs::remove_file(data.path().join("session-epochs.json")).unwrap();
    std::fs::create_dir(data.path().join("session-epochs.json")).unwrap();
    assert_eq!(logout(fresh, fresh_csrf).await, 500);
    assert_eq!(auth::min_session_epoch(&server, &user("admin", 0)), 1);
    task.abort();
}

#[tokio::test]
async fn reconcile_keeps_known_repository_with_malformed_listing_only_for_its_owner() {
    // Second listing: the account was renamed between the two API reads.
    for listing in [
        json!([{"id": 1, "full_name": 5}, {"id": 3}, {"id": 4}]),
        json!([
            {"id": 1, "full_name": "renamed/repo", "default_branch": "main"},
            {"id": 3, "full_name": "renamed/other", "default_branch": "main"},
            {"id": 4, "full_name": "renamed/new", "default_branch": "main"}
        ]),
    ] {
        reconcile_unusable_listing(listing).await;
    }
}

async fn reconcile_unusable_listing(listing: Value) {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    {
        let mut dashboard = server.dashboard.lock().await;
        guidance_repo(&mut dashboard);
        dashboard.repos.insert(
            "outside/repo".into(),
            dashboard::RepoInfo {
                repo: events::Repo::parse(
                    &json!({"id": 3, "full_name": "outside/repo", "default_branch": "main"}),
                    9,
                )
                .unwrap(),
                private: false,
                html_url: "https://github.com/outside/repo".into(),
                has_override: false,
                open_prs: Some(2),
            },
        );
    }
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"id": 9, "account": {"login": "owner"}}])),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/app/installations/9/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token": "t"})))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"repositories": listing})))
        .mount(&mock)
        .await;
    reconcile::once(&server).await.unwrap();
    let dashboard = server.dashboard.lock().await;
    let names: Vec<_> = dashboard.repos.keys().cloned().collect();
    assert_eq!(names, ["owner/repo"]);
    assert_eq!(dashboard.repos["owner/repo"].repo.id, 1);
}

#[tokio::test]
async fn guidance_file_reads_survive_a_failed_repository_config_blob() {
    let mock = MockServer::start().await;
    let (_data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    let (cookie, _) = administrator(&server).await;
    guidance_repo(&mut *server.dashboard.lock().await);
    let (agent_sha, config_sha) = ("b".repeat(40), "c".repeat(40));
    Mock::given(method("POST"))
        .and(path("/app/installations/9/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token": "t"})))
        .mount(&mock)
        .await;
    // Three tree reads: a failed config read keeps the snapshot out of the cache.
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/trees/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sha": "a".repeat(40), "tree": [
            {"path": "AGENTS.md", "type": "blob", "mode": "100644", "sha": agent_sha, "size": 5},
            {"path": "revera.yaml", "type": "blob", "mode": "100644", "sha": config_sha, "size": 5}
        ]})))
        .expect(3)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/repo/git/blobs/{config_sha}")))
        .respond_with(ResponseTemplate::new(500))
        .expect(3)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/repo/git/blobs/{agent_sha}")))
        .respond_with(ResponseTemplate::new(200).set_body_string("rules"))
        .expect(1)
        .mount(&mock)
        .await;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::new();
    let target = format!("{url}/api/repos/owner/repo/guidance");
    for _ in 0..2 {
        let response = client
            .get(&target)
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
        let body: Value = response.json().await.unwrap();
        assert!(body["error"].as_str().unwrap().contains("HTTP 500"));
    }
    let response = client
        .get(format!("{target}/file?path=AGENTS.md"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "rules");
    task.abort();
}

#[tokio::test]
async fn queued_token_requests_share_a_failed_mint_without_caching_it() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/app/installations/9/access_tokens"))
        .respond_with(ResponseTemplate::new(404).set_delay(std::time::Duration::from_millis(300)))
        .expect(2)
        .mount(&mock)
        .await;
    let api = app::Api::new(mock.uri()).unwrap();
    let app = test_app();
    let mint = || api.installation_token(&app, 9, Some(1), app::Permissions::ReadPulls);
    let (first, second, third) = tokio::join!(mint(), mint(), mint());
    for result in [first, second, third] {
        let error = result.unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<app::ApiStatus>()
                .map(|status| status.0),
            Some(reqwest::StatusCode::NOT_FOUND)
        );
        assert!(error.downcast_ref::<app::ApiStatus>().unwrap().denied());
    }
    // A request that starts after the failure mints again.
    assert!(mint().await.is_err());
}

#[path = "regressions.rs"]
mod regressions;

#[path = "live_regressions.rs"]
mod live_regressions;

#[path = "backoff_tests.rs"]
mod backoff_tests;

#[path = "indexing_tests.rs"]
mod indexing_tests;

#[path = "mention_tests.rs"]
mod mention_tests;

#[path = "dashboard_qol_tests.rs"]
mod dashboard_qol_tests;

#[path = "external_tests.rs"]
mod external_tests;
#[path = "handoff_tests.rs"]
mod handoff_tests;
#[path = "installation_tests.rs"]
mod installation_tests;
#[path = "pr_races_tests.rs"]
mod pr_races_tests;
#[path = "pulls_tests.rs"]
mod pulls_tests;

#[path = "playbook_tests.rs"]
mod playbook_tests;

fn user(login: &str, id: u64) -> auth::User {
    auth::User {
        login: login.into(),
        id,
        avatar_url: String::new(),
    }
}

/// Sign in through GitHub as `login` with this account id; the callback status.
async fn sign_in(mock: &MockServer, server: &Arc<Server>, login: &str, id: u64) -> u16 {
    mock.reset().await;
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token": "t"})))
        .mount(mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "login": login, "id": id, "avatar_url": "https://example.com/avatar"
        })))
        .mount(mock)
        .await;
    let (url, task) = http(server.clone()).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let start = client.get(format!("{url}/auth/login")).send();
    let start = start.await.unwrap();
    let cookie = start.headers()["set-cookie"].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap();
    let state: Value =
        auth::verify(&server.session_key, cookie.split_once('=').unwrap().1).unwrap();
    let nonce = state["nonce"].as_str().unwrap();
    let response = client
        .get(format!("{url}/auth/callback?code=abc&state={nonce}"))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    task.abort();
    response.status().as_u16()
}

#[tokio::test]
async fn administrator_access_follows_the_account_not_the_login() {
    let mock = MockServer::start().await;
    let (data, server) = server(&mock, runner::Runner::current().unwrap(), true).await;
    {
        let mut dashboard = server.dashboard.lock().await;
        dashboard.preferences.admins = vec!["Alice".into()];
        dashboard.installations = 1;
    }
    assert_eq!(sign_in(&mock, &server, "alice", 1).await, 303);
    // alice renames her account, and someone else registers the old login
    assert_eq!(sign_in(&mock, &server, "alice", 2).await, 403);
    assert_eq!(sign_in(&mock, &server, "alice-new", 1).await, 303);
    assert_eq!(sign_in(&mock, &server, "mallory", 3).await, 403);
    assert_eq!(sign_in(&mock, &server, "alice", 2).await, 403);
    // also after a restart
    let saved = dashboard::Dashboard::load(data.path(), &reconcile::Seen::default())
        .unwrap()
        .preferences;
    // versions before this one reject fields they do not know
    let settings = std::fs::read_to_string(data.path().join("settings.json")).unwrap();
    assert!(!settings.contains("admin_accounts"));
    assert!(saved.admin("alice-new", 1) && !saved.admin("alice", 2));
    // the new login is what approvals check
    assert_eq!(saved.admins, ["alice-new"]);

    // an open session of the wrong account ends too
    let session = |id: u64, epoch: u64| {
        let session = auth::Session {
            user: auth::User {
                login: "alice".into(),
                id,
                avatar_url: String::new(),
            },
            csrf: "c".into(),
            exp: crate::timeutil::now_unix() + 3600,
            kind: "session".into(),
            epoch,
        };
        let cookie = auth::sign(&server.session_key, &session);
        let mut headers = axum::http::HeaderMap::new();
        let value = format!("{}={cookie}", auth::SESSION);
        headers.insert("Cookie", value.parse().unwrap());
        headers
    };
    assert!(auth::session(&server, &session(1, 0)).await.is_some());
    assert!(auth::session(&server, &session(2, 0)).await.is_none());

    // signing out under the new login ends sessions from before the rename
    let (url, task) = http(server.clone()).await;
    let renamed = auth::Session {
        user: user("alice-new", 1),
        csrf: "c".into(),
        exp: crate::timeutil::now_unix() + 3600,
        kind: "session".into(),
        epoch: 0,
    };
    let cookie = format!(
        "{}={}",
        auth::SESSION,
        auth::sign(&server.session_key, &renamed)
    );
    let post = |path: &str, body: Value| {
        reqwest::Client::new()
            .put(format!("{url}{path}"))
            .header("Cookie", &cookie)
            .header("X-Revera-CSRF", "c")
            .json(&body)
            .send()
    };
    // a form opened before the rename cannot bring the old login back
    let stale = json!({"admins": ["alice", "bob"], "previous_admins": ["alice"]});
    let response = post("/api/settings/server", stale).await.unwrap();
    assert_eq!(response.status(), 409);
    let legacy = json!({"admins": ["alice"], "review_drafts": true});
    let response = post("/api/settings/server", legacy).await.unwrap();
    assert_eq!(response.status(), 409);
    let fresh = json!({"admins": ["alice-new", "bob"], "previous_admins": ["alice-new"]});
    let response = post("/api/settings/server", fresh).await.unwrap();
    assert_eq!(response.status(), 200);
    // even one with a higher epoch than the new login ever had
    server.session_epochs.lock().unwrap().insert(
        "alice".into(),
        auth::SessionEpoch {
            epoch: 3,
            until: i64::MAX,
        },
    );
    assert!(auth::session(&server, &session(1, 3)).await.is_some());
    let response = reqwest::Client::new()
        .post(format!("{url}/api/logout"))
        .header("Cookie", &cookie)
        .header("X-Revera-CSRF", "c")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(auth::session(&server, &session(1, 3)).await.is_none());
    task.abort();
}

#[tokio::test]
async fn an_interrupted_administrator_change_keeps_the_account_ids() {
    let data = tempfile::tempdir().unwrap();
    std::fs::create_dir(data.path().join("jobs")).unwrap();
    let load = || {
        dashboard::Dashboard::load(data.path(), &reconcile::Seen::default())
            .unwrap()
            .preferences
    };
    let mut preferences = dashboard::Preferences {
        admins: vec!["alice".into()],
        ..Default::default()
    };
    preferences.admin_accounts.insert("alice".into(), 1);
    dashboard::write_preferences(data.path(), &preferences).unwrap();
    let settings = data.path().join("settings.json");
    let before = std::fs::read(&settings).unwrap();
    // both IDs are on disk while settings.json has one login or the other
    let ids = data.path().join("admin-accounts.json");
    std::fs::write(&ids, r#"{"alice": 1, "alice-new": 1}"#).unwrap();
    assert!(load().admin("alice-new", 1) && !load().admin("alice", 2));
    preferences.admins = vec!["alice-new".into()];
    std::fs::write(&settings, serde_json::to_vec(&preferences).unwrap()).unwrap();
    assert!(load().admin("alice-new", 1) && !load().admin("alice-new", 2));
    // a failed settings write leaves the old state usable
    std::fs::remove_file(&settings).unwrap();
    std::fs::create_dir(&settings).unwrap();
    assert!(dashboard::write_preferences(data.path(), &preferences).is_err());
    std::fs::remove_dir(&settings).unwrap();
    std::fs::write(&settings, before).unwrap();
    assert!(load().admin("alice", 1) && !load().admin("alice", 2));
}
