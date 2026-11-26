//! Liveness, readiness, version, and runtime introspection.
//!
//! These four are the only endpoints the Python source places outside the auth
//! gate (`app.py:264-276`), and all four are genuinely safe to expose: they
//! reveal nothing beyond what a client needs to decide whether the server is up.
//!
//! `/api/backgrounds` is deliberately **not** in this module. The Python source
//! serves it with no authentication (`app.py:940-943`); it is a sandbox page for
//! prototyping background effects and is gated to admin in the Rust port, which
//! is recorded as a deliberate fix in `INCOMPLETE.md`.

use {
    axum::{
        Json,
        extract::{Extension, State},
        response::IntoResponse,
    },
    serde::Serialize,
};

use crate::{AppState, identity::AuthContext, middleware::security::CspNonce};

/// Application version.
///
/// Re-exported from `odysseus-domain` rather than restated: the CLI, the API
/// route and the Python source must all report the same version, and a second
/// literal here would drift the moment one of them is bumped. The old local
/// value was `"0.1.0"` while the Python's `APP_VERSION` and the CLI reported
/// `"1.0.3"` — the API was telling users the wrong version.
pub use odysseus_domain::constants::APP_VERSION;

/// Liveness. Always 200 if the process is serving.
///
/// Returns a fixed timestamp-free body: `/api/health` is polled, and formatting a
/// clock on every poll is measurable noise.
pub async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "healthy" }))
}

/// The application version.
pub async fn version() -> Json<VersionBody> {
    Json(VersionBody {
        version: APP_VERSION,
    })
}

/// Readiness: 200 only when every critical subsystem is whole, else 503.
///
/// Distinct from `/api/health`, which is liveness. An orchestrator must be able
/// to tell "the process is up but the database is unusable" from "the process
/// works". The Python source does the same (`app.py:988-997`).
///
/// # Errors
///
/// Returns [`crate::AppError::Unavailable`] if the database cannot be opened,
/// which is what makes the endpoint 503 rather than 200.
pub async fn ready(State(state): State<AppState>) -> Result<Json<ReadinessBody>, crate::AppError> {
    // Opening a connection is the cheapest real check that the database is
    // usable; it runs on the blocking pool per D11.
    //
    // The `?` is load-bearing. `spawn_blocking` returns
    // `Result<Result<Connection, StoreError>, JoinError>`, and peeling only the
    // outer `JoinError` — then discarding the inner — reported `ready: true`
    // while every DB-backed route was 500ing, so a degraded instance was never
    // recycled. §5 forbids swallowing a write error, and this is the same shape.
    odysseus_store::blocking::spawn_blocking({
        let store = state.store.clone();
        move || store.connect()
    })
    .await
    .map_err(|e| crate::AppError::Unavailable(format!("database check failed: {e}")))?
    .map_err(|e| crate::AppError::Unavailable(format!("database unusable: {e}")))?;

    // Data-directory writability is a real probe, not a stat: Python writes a
    // uniquely named file and removes it, so a read-only mount is caught. The
    // store owns the path; IO runs on the blocking pool per D11.
    let store = state.store.clone();
    let data_dir_probe = odysseus_store::blocking::spawn_blocking(move || {
        let dir = store.data_dir().map_err(|e| e.to_string())?;
        let probe = dir.join(format!(".ready_probe_{}", std::process::id()));
        std::fs::write(&probe, b"ok").map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&probe);
        Ok::<_, String>(dir.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| crate::AppError::Unavailable(format!("data-dir check failed: {e}")))?;

    let mut checks = std::collections::BTreeMap::new();
    checks.insert(
        "database".to_owned(),
        ReadinessCheck {
            ok: true,
            error: None,
            path: None,
            local: None,
        },
    );
    let (dir_ok, value) = match data_dir_probe {
        Ok(path) => (true, path),
        Err(error) => (false, error),
    };
    checks.insert(
        "data_dir".to_owned(),
        ReadinessCheck {
            ok: dir_ok,
            error: (!dir_ok).then_some(value.clone()),
            path: dir_ok.then_some(value),
            local: None,
        },
    );
    let local_first = true; // sqlite on the data directory is the only backend
    checks.insert(
        "local_first".to_owned(),
        ReadinessCheck {
            ok: true,
            error: None,
            path: None,
            local: Some(local_first),
        },
    );
    let ready = checks.values().all(|check| check.ok);
    let timestamp = odysseus_store::datetime::format(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs().cast_signed()),
    );
    Ok(Json(ReadinessBody {
        ready,
        version: APP_VERSION,
        schema_version: odysseus_store::schema::TARGET_VERSION,
        checks,
        local_first,
        timestamp,
    }))
}

/// Runtime facts a client needs to decide how to reach a model.
pub async fn runtime() -> Json<RuntimeBody> {
    Json(RuntimeBody {
        in_docker: in_docker(),
        ollama_base_url: ollama_base_url(),
    })
}

/// The UI has not been built yet.
///
/// Server-renders the Leptos shell (T0101).
///
/// Replaces the 503 placeholder this used to return. The 503 was honest — it named
/// what was missing and pointed at the live API — so the replacement has to be
/// honest too, which is why the shell itself says chat and sessions are not built
/// (`odysseus-ui`, `AGENTS.md` N2) rather than rendering an empty chat window.
///
/// Also installed as the router **fallback**, so an unknown page renders the
/// Leptos `NotFound` route inside the real document instead of axum's empty body —
/// the shell owns the 404 body precisely because it owns the document. A path
/// under `/api/` is excluded: those clients are programs, and handing an HTML
/// document to one turns a missing endpoint into a parse error instead of a
/// diagnosable status.
///
/// The `leptos_routes` trait extension is deliberately not used. It needs a
/// `LeptosOptions` and a `generate_route_list` listing, and its `app_fn` /
/// `additional_context` closures are `'static` and take no arguments — so a
/// per-request CSP nonce cannot be threaded into them without a task-local.
/// `render_app_to_stream_with_context` returns a handler that takes the
/// `Request` directly, and its `handle_response` reads the path from
/// `req.uri()` to build the router's location, so calling it with the real request
/// gives both correct route resolution and a per-request nonce with no extra
/// plumbing.
///
/// The nonce comes from the same [`CspNonce`] the security middleware put in the
/// request extensions and interpolated into the `script-src` header. A script
/// whose nonce does not match that header is refused by the browser, so reading it
/// from anywhere else would produce a page that is styled but dead.
pub async fn ui_shell(
    State(state): State<AppState>,
    Extension(nonce): Extension<CspNonce>,
    auth: Option<Extension<AuthContext>>,
    request: axum::http::Request<axum::body::Body>,
) -> axum::response::Response {
    if request.uri().path().starts_with("/api/") {
        return crate::AppError::Status {
            status: axum::http::StatusCode::NOT_FOUND,
            message: String::from("no such endpoint"),
        }
        .into_response();
    }

    leptos_axum::render_app_to_stream_with_context(
        move || {
            leptos::prelude::provide_context(odysseus_ui::Nonce(nonce.0.clone()));
            // The shell is reachable without auth (login/first-run). Only
            // provide the store gateway when a request identity exists; the
            // session UI fetches real sessions through this context.
            if let Some(Extension(auth)) = &auth
                && let Err(error) = crate::server_fns::provide_session_gateway(auth, &state)
            {
                tracing::warn!(error = %error.message, "session gateway unavailable for SSR request");
            }

            // Leptos's own nonce, replaced with ours.
            //
            // `handle_response` calls `leptos::nonce::provide_nonce()` before it
            // invokes this closure, which generates a **fresh random** nonce and
            // stamps it onto the hydration `<script>` tags. Nothing makes it match
            // the one in our `script-src`. So out of the box Leptos emits
            // `<script nonce="12E3Gq...">` under a header that authorises
            // `<script nonce="cbd0ba...">` — the browser refuses both hydration
            // scripts, and the page silently never becomes interactive. No status
            // code and no server log betrays it.
            //
            // Overriding it here is the only fix available: `Nonce`'s field is
            // `pub(crate)`, but `Nonce::from_value` is public, and this closure runs
            // after `provide_contexts`, so the provided value shadows Leptos's.
            // `tests/ui_shell.rs` asserts every `<script>` carries the header nonce,
            // which is the assertion that would have caught this.
            leptos::prelude::provide_context(leptos::nonce::Nonce::from_value(nonce.0.clone()));
        },
        odysseus_ui::App,
    )(request)
    .await
}

/// `/api/version` body.
#[derive(Debug, Serialize)]
pub struct VersionBody {
    /// The application version.
    pub version: &'static str,
}

/// One readiness check, from `src/readiness.py:15-53`.
#[derive(Debug, Serialize)]
pub struct ReadinessCheck {
    /// Whether this subsystem is whole.
    pub ok: bool,
    /// The error message when the check failed, never a secret or a URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The checked data directory path, when this is the `data_dir` check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Whether storage stays on this host, for the `local_first` check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local: Option<bool>,
}

/// `/api/ready` body, extended with the Python readiness report shape.
#[derive(Debug, Serialize)]
pub struct ReadinessBody {
    /// True only when every critical subsystem is whole.
    pub ready: bool,
    /// The application version.
    pub version: &'static str,
    /// The database schema version.
    pub schema_version: u32,
    /// The per-subsystem checks, keyed by name (`database`, `data_dir`, `local_first`).
    pub checks: std::collections::BTreeMap<String, ReadinessCheck>,
    /// Informational: storage stays on this host. NEVER makes readiness fail.
    pub local_first: bool,
    /// UTC ISO-8601 timestamp of this probe.
    pub timestamp: String,
}

/// `/api/runtime` body.
#[derive(Debug, Serialize)]
pub struct RuntimeBody {
    /// True when running inside a container.
    pub in_docker: bool,
    /// Where an Ollama instance is expected.
    pub ollama_base_url: String,
}

/// Detect a container, mirroring `app.py:1001-1008`.
fn in_docker() -> bool {
    if std::path::Path::new("/.dockerenv").exists() {
        return true;
    }
    // Fall back to cgroup inspection, as the Python source does when
    // `/.dockerenv` is absent (some runtimes do not create it).
    std::fs::read_to_string("/proc/1/cgroup").is_ok_and(|cgroup| {
        ["docker", "containerd", "kubepods"]
            .iter()
            .any(|marker| cgroup.contains(marker))
    })
}

/// Resolve the Ollama base URL, mirroring `app.py:1009-1016`.
///
/// Inside a container the host's Ollama is reached over `host.docker.internal`,
/// because `127.0.0.1` there is the container itself.
fn ollama_base_url() -> String {
    for var in ["OLLAMA_BASE_URL", "OLLAMA_URL"] {
        let Some(value) = std::env::var(var).ok() else {
            continue;
        };
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if in_docker() {
        String::from("http://host.docker.internal:11434/v1")
    } else {
        String::from("http://127.0.0.1:11434/v1")
    }
}

#[cfg(test)]
mod tests {
    use {
        super::ready,
        axum::{
            Router,
            body::Body,
            http::{Request, StatusCode},
            routing::get,
        },
        odysseus_store::Store,
        std::sync::Arc,
        tower::ServiceExt as _,
    };

    use crate::AppState;

    fn state_over(store: Store) -> AppState {
        let auth = odysseus_store::auth::AuthStore::new(store.data_dir().expect("data dir"));
        AppState {
            api_tokens: Arc::new(odysseus_store::api_tokens::ApiTokenStore::new(
                store.clone(),
            )),
            sessions: odysseus_store::sessions::SessionStore::new(store.clone()),
            auth: Arc::new(auth),
            store: Arc::new(store),
            login_limiter: Arc::new(odysseus_store::ratelimit::RateLimiter::new(
                crate::routes::auth::LOGIN_MAX_REQUESTS,
                std::time::Duration::from_secs(crate::routes::auth::LOGIN_WINDOW_SECONDS),
            )),
            setup_limiter: Arc::new(odysseus_store::ratelimit::RateLimiter::new(
                crate::routes::auth::SETUP_MAX_REQUESTS,
                std::time::Duration::from_secs(crate::routes::auth::SETUP_WINDOW_SECONDS),
            )),
            internal_tool_token: Arc::from("t"),
            localhost_bypass: false,
            request_timeout: std::time::Duration::from_secs(45),
            slow_request_threshold: std::time::Duration::from_secs_f64(0.75),
        }
    }

    async fn probe(state: AppState) -> StatusCode {
        Router::new()
            .route("/api/ready", get(ready))
            .with_state(state)
            .oneshot(
                Request::builder()
                    .uri("/api/ready")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("oneshot")
            .status()
    }

    #[tokio::test]
    async fn readiness_is_200_when_the_database_opens() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = state_over(Store::open(dir.keep().join("app.db")));
        assert_eq!(probe(state).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn readiness_is_503_when_the_database_cannot_be_opened() {
        // The whole reason `/api/ready` exists separately from `/api/health`. This
        // branch was unreachable: the handler peeled the outer `JoinError` and
        // discarded the inner `Result`, so it reported `ready: true` while every
        // DB-backed route was failing, and an orchestrator never recycled the
        // instance.
        let dir = tempfile::tempdir().expect("tempdir");
        // A regular file where a directory must be: `connect` calls
        // `create_dir_all` on the parent, which cannot succeed.
        let blocker = dir.keep().join("not-a-dir");
        std::fs::write(&blocker, b"x").expect("write blocker");

        let state = state_over(Store::open(blocker.join("nested").join("app.db")));
        assert_eq!(
            probe(state).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "an unusable database must not report ready"
        );
    }
}
