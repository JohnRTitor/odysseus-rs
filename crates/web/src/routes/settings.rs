//! `/api/auth/settings` routes.
//!
//! Ports the app-settings endpoints of `routes/auth_routes.py`. This route is
//! in `AUTH_EXEMPT_EXACT`, so the auth gate returns before inserting an
//! `AuthContext`; like `/api/auth/status`, it resolves the caller from the
//! session cookie itself.
//!
//! The security property is the scrubber: **every** non-admin (or anonymous)
//! response goes through [`scrub_settings`], so a provider key or password can
//! never reach a caller who is not an administrator. The store module applies
//! the Python's numeric clamping and only accepts known, non-retired keys.

use {
    axum::{Json, Router, extract::State, http::HeaderMap, routing::get},
    odysseus_store::{
        StoreError,
        settings::{
            SETTINGS_FILE_NAME, SettingsError, SettingsStore, scrub_settings,
            without_retired_settings,
        },
    },
    serde_json::Value,
};

use crate::{
    AppState,
    error::{AppError, AppResult},
};

/// Mount the settings endpoints.
pub fn routes() -> Router<AppState> {
    Router::new().route("/api/auth/settings", get(get_settings).post(set_settings))
}

/// Points at `<data dir>/settings.json`, as `src/constants.py` does.
fn settings_store(state: &AppState) -> AppResult<SettingsStore> {
    Ok(SettingsStore::new(
        state.store.data_dir()?.join(SETTINGS_FILE_NAME),
    ))
}

/// Maps a settings-store failure onto a transport error.
fn to_app_error(error: SettingsError) -> AppError {
    match error {
        SettingsError::Io { path, source } => AppError::Store(StoreError::Io { path, source }),
        SettingsError::NotAnInteger(key) => {
            AppError::BadRequest(format!("{key} must be an integer"))
        }
    }
}

/// Resolves the caller from the session cookie. A bearer token has no place on
/// an exempt route the gate never validated; treating it as anonymous fails
/// closed toward showing fewer secrets.
async fn current_user(state: &AppState, headers: &HeaderMap) -> AppResult<Option<String>> {
    match crate::middleware::auth::session_cookie(headers) {
        Some(token) => state.validate_session(&token).await,
        None => Ok(None),
    }
}

/// Whether the named account is an administrator.
///
/// A lookup failure is **not** an admin grant: it falls back to `false`, which
/// makes the answer scrubbed on GET and forbidden on POST. That is the safe
/// direction for a secret-bearing endpoint.
async fn is_admin(state: &AppState, user: Option<&String>) -> bool {
    let Some(name) = user else {
        return false;
    };
    matches!(state.is_admin(name).await, Ok(true))
}

/// Loads settings off the async runtime (`AGENTS.md` §6 / D11).
async fn load(state: &AppState) -> AppResult<Value> {
    let store = settings_store(state)?;
    tokio::task::spawn_blocking(move || store.load())
        .await
        .map_err(|_| AppError::Store(StoreError::Interrupted))?
        .map_err(to_app_error)
}

/// `GET /api/auth/settings` — full settings for an admin, scrubbed for everyone
/// else. Keybinds and TTS preferences live here, so the pre-login page needs it.
async fn get_settings(State(state): State<AppState>, headers: HeaderMap) -> AppResult<Json<Value>> {
    let user = current_user(&state, &headers).await?;
    let admin = is_admin(&state, user.as_ref()).await;
    let visible = without_retired_settings(&load(&state).await?);
    let body = if admin {
        visible
    } else {
        scrub_settings(&visible)
    };
    Ok(Json(body))
}

/// `POST /api/auth/settings` — admin-only update with numeric clamping.
///
/// The whole read-modify-write runs in one blocking task: two concurrent saves
/// runs in one blocking task, and the atomic write must not block the async
/// runtime. Concurrent admin saves may race on read-modify-write (as in
/// Python); the atomic write prevents torn files, not lost updates.
async fn set_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let user = current_user(&state, &headers).await?;
    if !is_admin(&state, user.as_ref()).await {
        return Err(AppError::Forbidden(String::from("Admin only")));
    }
    let Some(body_map) = body.as_object().cloned() else {
        return Err(AppError::BadRequest(String::from(
            "settings must be an object",
        )));
    };
    let store = settings_store(&state)?;
    let result =
        tokio::task::spawn_blocking(move || -> std::result::Result<Value, SettingsError> {
            let loaded = store.load()?;
            let mut current = match loaded {
                Value::Object(map) => map,
                _ => odysseus_store::settings::default_settings(),
            };
            store.apply_update(&mut current, &body_map)?;
            let merged = Value::Object(current);
            store.save(&merged)?;
            Ok(without_retired_settings(&merged))
        })
        .await
        .map_err(|_| AppError::Store(StoreError::Interrupted))?
        .map_err(to_app_error)?;
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        axum::{
            body::Body,
            http::{Request, StatusCode},
        },
        odysseus_store::{
            Store, api_tokens::ApiTokenStore, auth::AuthStore, ratelimit, sessions::SessionStore,
        },
        serde_json::json,
        std::{os::unix::fs::PermissionsExt as _, sync::Arc},
        tower::ServiceExt as _,
    };

    const SECRET: &str = "SK-secret-do-not-leak-12345";

    fn test_state() -> (AppState, tempfile::TempDir, SettingsStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path().join("app.db"));
        store.migrate().expect("migrate");
        let auth = AuthStore::new(store.data_dir().expect("data dir"));
        auth.prepare().expect("prepare");
        auth.create_user("admin", "correct horse battery staple", true)
            .expect("create admin");
        auth.create_user("bob", "correct horse battery staple", false)
            .expect("create bob");
        let settings = SettingsStore::new(dir.path().join(SETTINGS_FILE_NAME));
        // Seed a provider key that must never reach a non-admin.
        settings
            .save(&json!({"brave_api_key": SECRET, "tts_voice": "nova"}))
            .expect("seed settings");
        let state = AppState {
            api_tokens: Arc::new(ApiTokenStore::new(store.clone())),
            sessions: SessionStore::new(store.clone()),
            auth: Arc::new(auth),
            store: Arc::new(store),
            internal_tool_token: Arc::from("test-token"),
            localhost_bypass: false,
            login_limiter: Arc::new(ratelimit::RateLimiter::new(
                15,
                std::time::Duration::from_secs(60),
            )),
            setup_limiter: Arc::new(ratelimit::RateLimiter::new(
                3,
                std::time::Duration::from_secs(300),
            )),
            request_timeout: std::time::Duration::from_secs(45),
            slow_request_threshold: std::time::Duration::from_secs_f64(0.75),
        };
        (state, dir, settings)
    }

    fn token_for(state: &AppState, name: &str) -> String {
        state.auth.issue_token(name).expect("issue token")
    }

    fn get_request(cookie: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().uri("/api/auth/settings");
        if let Some(token) = cookie {
            builder = builder.header(
                axum::http::header::COOKIE,
                format!("{}={}", crate::middleware::auth::SESSION_COOKIE, token),
            );
        }
        builder.body(Body::empty()).expect("request")
    }

    fn post_request(cookie: Option<&str>, body: &Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/api/auth/settings")
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        if let Some(token) = cookie {
            builder = builder.header(
                axum::http::header::COOKIE,
                format!("{}={}", crate::middleware::auth::SESSION_COOKIE, token),
            );
        }
        builder.body(Body::from(body.to_string())).expect("request")
    }

    async fn send(router: Router, request: Request<Body>) -> (StatusCode, Value, String) {
        let response = router.oneshot(request).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 128 * 1024)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value, text)
    }

    /// The load-bearing secrecy test: an anonymous reader and a signed-in
    /// non-admin must never receive the configured provider key.
    #[tokio::test]
    async fn non_admin_and_anonymous_gets_are_scrubbed() {
        let (state, _dir, _settings) = test_state();
        let router = routes().with_state(state.clone());
        let bob = token_for(&state, "bob");

        for cookie in [None, Some(bob.as_str())] {
            let (status, value, text) = send(router.clone(), get_request(cookie)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(value["brave_api_key"], json!(""));
            assert!(
                !text.contains(SECRET),
                "secret leaked to {cookie:?}: {text}"
            );
            // Non-secret preferences survive the scrub.
            assert_eq!(value["tts_voice"], json!("nova"));
            assert_eq!(value["tts_provider"], json!("disabled"));
        }
    }

    #[tokio::test]
    async fn an_admin_get_receives_the_full_settings() {
        let (state, _dir, _settings) = test_state();
        let router = routes().with_state(state.clone());
        let admin = token_for(&state, "admin");
        let (status, value, _) = send(router, get_request(Some(&admin))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["brave_api_key"], json!(SECRET));
    }

    /// A non-admin must not be able to write settings at all.
    #[tokio::test]
    async fn non_admin_post_is_forbidden() {
        let (state, _dir, _settings) = test_state();
        let router = routes().with_state(state.clone());
        let bob = token_for(&state, "bob");
        let (status, _, _) = send(
            router,
            post_request(Some(&bob), &json!({"tts_voice": "nova"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// Admin updates clamp numbers, ignore unknown/retired keys, and persist
    /// atomically with 0600 permissions.
    #[tokio::test]
    async fn admin_post_clamps_and_persists_with_owner_only_permissions() {
        let (state, _dir, settings) = test_state();
        let router = routes().with_state(state.clone());
        let admin = token_for(&state, "admin");
        let (status, value, _) = send(
            router,
            post_request(
                Some(&admin),
                &json!({
                    "agent_max_rounds": 9000,
                    "agent_max_tool_calls": -5,
                    "tts_voice": "onyx",
                    "invented_key": true,
                    "default_model_fallbacks": ["should-not-stick"]
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["agent_max_rounds"], json!(200));
        assert_eq!(value["agent_max_tool_calls"], json!(0));
        assert_eq!(value["tts_voice"], json!("onyx"));
        assert!(value.get("invented_key").is_none());
        assert!(value.get("default_model_fallbacks").is_none());

        let reloaded = settings.load().expect("load persisted");
        assert_eq!(reloaded["agent_max_rounds"], json!(200));
        assert_eq!(reloaded["default_model_fallbacks"], json!([]));

        let mode = std::fs::metadata(settings.path())
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "settings.json must stay owner-only");
    }

    #[tokio::test]
    async fn a_non_integer_numeric_setting_is_a_400() {
        let (state, _dir, _settings) = test_state();
        let router = routes().with_state(state.clone());
        let admin = token_for(&state, "admin");
        let (status, value, _) = send(
            router,
            post_request(Some(&admin), &json!({"agent_max_rounds": "many"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            value["message"]
                .as_str()
                .is_some_and(|message| message.contains("agent_max_rounds")),
            "the error must name the bad key: {value}"
        );
    }
}
