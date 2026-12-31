use super::{Server, assets};
use axum::{
    Json,
    extract::{Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use futures_util::FutureExt;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{collections::HashMap, path::Path, sync::Arc};

pub const SESSION: &str = "revera_session";
pub const SETUP: &str = "revera_setup";
const STATE: &str = "revera_oauth";
const SESSION_TTL_SECS: i64 = 14 * 86400;
const SESSION_EPOCHS_FILE: &str = "session-epochs.json";
/// Well under common proxy timeouts (Cloudflare gives up after 100 s).
const SIGN_IN_RECONCILE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
/// A reconcile started by a first sign-in, which later sign-ins wait on.
pub(super) type Refresh =
    futures_util::future::Shared<futures_util::future::BoxFuture<'static, ()>>;

#[derive(Clone, Serialize, Deserialize)]
pub struct User {
    pub login: String,
    /// 0 in sessions from versions that did not record it.
    #[serde(default)]
    pub id: u64,
    pub avatar_url: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub user: User,
    pub csrf: String,
    pub exp: i64,
    pub kind: String,
    #[serde(default)]
    pub epoch: u64,
}

/// Minimum valid session epoch for a user, retained until every cookie with an
/// older epoch is guaranteed to have passed its `exp` timestamp.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SessionEpoch {
    pub epoch: u64,
    pub until: i64,
}

pub fn load_session_epochs(data: &Path) -> anyhow::Result<HashMap<String, SessionEpoch>> {
    let path = data.join(SESSION_EPOCHS_FILE);
    crate::fsutil::check_regular_target(&path)?;
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let bytes = std::fs::read(&path)?;
    let mut epochs: HashMap<String, SessionEpoch> = serde_json::from_slice(&bytes)?;
    let now = crate::timeutil::now_unix();
    epochs.retain(|_, entry| entry.until > now);
    Ok(epochs)
}

fn save_session_epochs(data: &Path, epochs: &HashMap<String, SessionEpoch>) -> anyhow::Result<()> {
    crate::fsutil::write_atomic_in(
        data,
        SESSION_EPOCHS_FILE,
        &serde_json::to_vec_pretty(epochs)?,
    )
}

pub fn min_session_epoch(server: &Server, user: &User) -> u64 {
    let now = crate::timeutil::now_unix();
    let epochs = server
        .session_epochs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    epoch_keys(user)
        .filter_map(|key| epochs.get(&key))
        .filter(|entry| entry.until > now)
        .map(|entry| entry.epoch)
        .max()
        .unwrap_or(0)
}

/// Signing out covers the login and the account, whose login may have changed.
fn epoch_keys(user: &User) -> impl Iterator<Item = String> {
    let account = (user.id != 0).then(|| format!("id:{}", user.id));
    std::iter::once(user.login.to_ascii_lowercase()).chain(account)
}

pub fn key(data: &Path) -> anyhow::Result<[u8; 32]> {
    let path = data.join("session-key");
    crate::fsutil::check_regular_target(&path)?;
    if path.exists() {
        return std::fs::read(path)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("session-key must contain exactly 32 bytes"));
    }
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|e| anyhow::anyhow!("generate session key: {e}"))?;
    crate::fsutil::write_secret_atomic(data, "session-key", &key)?;
    Ok(key)
}

pub fn sign(key: &[u8], payload: &impl Serialize) -> String {
    let encoded = BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(encoded.as_bytes());
    format!("{encoded}.{}", hex::encode(mac.finalize().into_bytes()))
}

pub fn verify<T: serde::de::DeserializeOwned>(key: &[u8], cookie: &str) -> Option<T> {
    let (encoded, signature) = cookie.split_once('.')?;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
    mac.update(encoded.as_bytes());
    mac.verify_slice(&hex::decode(signature).ok()?).ok()?;
    serde_json::from_slice(&BASE64_URL_SAFE_NO_PAD.decode(encoded).ok()?).ok()
}

pub fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|h| h.split(';'))
        .find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            (key == name).then_some(value)
        })
}

pub fn set_cookie(name: &str, value: &str, seconds: u64) -> String {
    format!("{name}={value}; Path=/; Max-Age={seconds}; HttpOnly; Secure; SameSite=Lax")
}

fn purpose(server: &Server, headers: &HeaderMap, cookie_name: &str, kind: &str) -> Option<Value> {
    let payload: Value = verify(&server.session_key, cookie(headers, cookie_name)?)?;
    (payload["kind"].as_str() == Some(kind)
        && payload["exp"].as_i64()? > crate::timeutil::now_unix())
    .then_some(payload)
}

pub fn bootstrap(server: &Server, headers: &HeaderMap) -> bool {
    purpose(server, headers, SETUP, "setup").is_some()
}

pub fn setup_nonce(server: &Server, headers: &HeaderMap) -> Option<String> {
    purpose(server, headers, SETUP, "setup")?["nonce"]
        .as_str()
        .map(str::to_owned)
}

pub async fn session(server: &Server, headers: &HeaderMap) -> Option<Session> {
    let session: Session = verify(&server.session_key, cookie(headers, SESSION)?)?;
    if session.kind != "session" || session.exp <= crate::timeutil::now_unix() {
        return None;
    }
    if session.epoch < min_session_epoch(server, &session.user) {
        return None;
    }
    let dashboard = server.dashboard.lock().await;
    dashboard
        .preferences
        .admin(&session.user.login, session.user.id)
        .then_some(session)
}

pub async fn guard(
    State(server): State<Arc<Server>>,
    mut request: Request,
    next: Next,
) -> Response {
    if matches!(request.uri().path(), "/api/session" | "/api/setup/manifest") {
        return next.run(request).await;
    }
    if server.setup.lock().await.app.is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(session) = session(&server, request.headers()).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) && !request
        .headers()
        .get("X-Revera-CSRF")
        .and_then(|h| h.to_str().ok())
        .is_some_and(|value| super::app::token_matches(&session.csrf, value))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    request.extensions_mut().insert(session);
    next.run(request).await
}

pub async fn setup(
    State(server): State<Arc<Server>>,
    Query(query): Query<super::SetupQuery>,
) -> Response {
    let setup = server.setup.lock().await;
    if setup.app.is_some() {
        // Reloading the wizard must work without reopening bootstrap authorization.
        return assets::page("/setup");
    }
    if !setup
        .token
        .as_ref()
        .is_some_and(|t| super::app::token_matches(t, &query.token))
    {
        // The SPA explains where the setup link comes from.
        let mut response = assets::page("/setup");
        *response.status_mut() = StatusCode::UNAUTHORIZED;
        return response;
    }
    let value = sign(
        &server.session_key,
        &json!({
            "kind": "setup", "exp": crate::timeutil::now_unix() + 3600,
            "nonce": uuid::Uuid::new_v4().simple().to_string()
        }),
    );
    let mut response = assets::page("/setup");
    response.headers_mut().insert(
        header::SET_COOKIE,
        set_cookie(SETUP, &value, 3600).parse().unwrap(),
    );
    response
}

pub async fn login(State(server): State<Arc<Server>>) -> Response {
    let Some(app) = server.setup.lock().await.app.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if app.client_secret.is_empty() {
        return (
            StatusCode::CONFLICT,
            "app.json has no client_secret; add the app's OAuth client secret",
        )
            .into_response();
    }
    let state = uuid::Uuid::new_v4().simple().to_string();
    let mut url = url::Url::parse("https://github.com/login/oauth/authorize").unwrap();
    url.query_pairs_mut()
        .append_pair("client_id", &app.client_id)
        .append_pair(
            "redirect_uri",
            &format!("{}/auth/callback", server.settings.public_url),
        )
        .append_pair("state", &state);
    let value = sign(
        &server.session_key,
        &json!({
            "kind": "oauth", "nonce": state, "exp": crate::timeutil::now_unix() + 600
        }),
    );
    let mut response = Redirect::to(url.as_str()).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        set_cookie(STATE, &value, 600).parse().unwrap(),
    );
    response
}

pub async fn callback(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    Query(query): Query<super::SetupQuery>,
) -> Response {
    let Some(state) = purpose(&server, &headers, STATE, "oauth") else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !state["nonce"]
        .as_str()
        .is_some_and(|s| super::app::token_matches(s, &query.state))
        || query.code.is_empty()
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(app) = server.setup.lock().await.app.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let result: anyhow::Result<User> = async {
        let redirect = format!("{}/auth/callback", server.settings.public_url);
        let token = server.api.oauth_token(&app, &query.code, &redirect).await?;
        let _redaction = crate::redact::ScopedSecret::new(&token);
        let value = server
            .api
            .request(reqwest::Method::GET, "/user", &token, None)
            .await?;
        let user: User = serde_json::from_value(value)?;
        anyhow::ensure!(user.id != 0, "GitHub returned no account ID");
        // This lock makes first-admin bootstrap a single atomic decision.
        server.dashboard.lock().await.authorize(
            &user.login,
            user.id,
            bootstrap(&server, &headers),
            &server.settings.data_dir,
        )?;
        Ok(user)
    }
    .await;
    let user = match result {
        Ok(user) => user,
        Err(e) => {
            tracing::warn!(
                "sign-in rejected: {}",
                crate::redact::diagnostic(&format!("{e:#}"))
            );
            return StatusCode::FORBIDDEN.into_response();
        }
    };
    let epoch = min_session_epoch(&server, &user);
    let session = Session {
        user,
        csrf: uuid::Uuid::new_v4().simple().to_string(),
        exp: crate::timeutil::now_unix() + SESSION_TTL_SECS,
        kind: "session".into(),
        epoch,
    };
    // A full reconcile can take a while on a large inventory; the browser
    // must never wait on one (proxies time out and the session cookie is
    // lost). Only a server with no known installation waits, briefly, so a
    // first sign-in can still go straight to installing the app. The pass runs
    // as its own task (a reconcile is not cancel-safe mid-repository) that
    // concurrent first sign-ins share rather than each starting another.
    if server.dashboard.lock().await.installations == 0 {
        let refresh = {
            let mut slot = server
                .sign_in_refresh
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match slot.as_ref().filter(|refresh| refresh.peek().is_none()) {
                Some(refresh) => refresh.clone(),
                None => {
                    let task = tokio::spawn({
                        let server = server.clone();
                        async move {
                            if let Err(error) = super::reconcile::once(&server).await {
                                tracing::warn!(
                                    "reconcile after sign-in: {}",
                                    crate::redact::diagnostic(&format!("{error:#}"))
                                );
                            }
                        }
                    });
                    let refresh = async move {
                        let _ = task.await;
                    }
                    .boxed()
                    .shared();
                    // Drive it to completion even after every waiter times out,
                    // so `peek` reports a finished pass and the next first
                    // sign-in starts a new one.
                    tokio::spawn(refresh.clone());
                    *slot = Some(refresh.clone());
                    refresh
                }
            }
        };
        let _ = tokio::time::timeout(SIGN_IN_RECONCILE_WAIT, refresh).await;
    } else {
        server.request_reconcile();
    }
    let redirect = if server.dashboard.lock().await.installations == 0 {
        format!("https://github.com/apps/{}/installations/new", app.slug)
    } else {
        format!("{}/", server.settings.public_url)
    };
    let mut response = Redirect::to(&redirect).into_response();
    for (name, value, seconds) in [
        (
            SESSION,
            sign(&server.session_key, &session),
            SESSION_TTL_SECS.unsigned_abs(),
        ),
        (STATE, String::new(), 0),
        (SETUP, String::new(), 0),
    ] {
        response.headers_mut().append(
            header::SET_COOKIE,
            set_cookie(name, &value, seconds).parse().unwrap(),
        );
    }
    response
}

pub async fn logout(
    State(server): State<Arc<Server>>,
    axum::Extension(session): axum::Extension<Session>,
) -> Response {
    // Writers are serialized so the snapshot below cannot lose a concurrent
    // logout; readers keep the epoch lock free while the file is written and
    // see the new epoch once it is durable. The blocking task keeps
    // serialization, persistence and publication together even if the client
    // disconnects mid-write.
    let persist = tokio::task::spawn_blocking(move || {
        let _writer = server.session_epochs_write.blocking_lock();
        let now = crate::timeutil::now_unix();
        let mut next = server
            .session_epochs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        next.retain(|_, entry| entry.until > now);
        // The account may have older sessions under another login, whose epoch
        // counted separately.
        let highest = next.values().map(|e| e.epoch).max().unwrap_or(0);
        for key in epoch_keys(&session.user) {
            let current = next.get(&key).copied();
            let floor = if key.starts_with("id:") { highest } else { 0 };
            next.insert(
                key,
                SessionEpoch {
                    epoch: current
                        .map_or(0, |e| e.epoch)
                        .max(session.epoch)
                        .max(floor)
                        .saturating_add(1),
                    until: current
                        .map_or(0, |e| e.until)
                        .max(now.saturating_add(SESSION_TTL_SECS)),
                },
            );
        }
        save_session_epochs(&server.settings.data_dir, &next)?;
        *server
            .session_epochs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .unwrap_or_else(|error| Err(anyhow::anyhow!("persist task failed: {error}")));
    if let Err(error) = persist {
        tracing::warn!(
            "logout revocation persist failed: {}",
            crate::redact::diagnostic(&format!("{error:#}"))
        );
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let mut response = Json(json!({"ok": true})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        set_cookie(SESSION, "", 0).parse().unwrap(),
    );
    response
}
