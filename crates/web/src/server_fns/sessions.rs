//! Server-side implementation of the session-list UI slice.
//!
//! This is where the `odysseus-ui` [`SessionGateway`](odysseus_ui::sessions::SessionGateway)
//! meets the real, owner-scoped [`SessionStore`]. The UI declares the Leptos
//! `#[server]` functions (its client stubs must live in the crate that is
//! compiled to wasm, and `odysseus-ui` cannot depend on this crate — the web
//! crate already depends on it for SSR, so the reverse edge would be a cycle);
//! this module owns every store call and every ownership decision.
//!
//! Two rules from `AGENTS.md` §7 are load-bearing here:
//!
//! * the owner is `AuthContext::effective_user`, **never** the `"api"`
//!   pseudo-user, so a paired client sees its owner's sessions;
//! * a session that is not the caller's — including a shared row — is a
//!   "not found" error, never one that confirms the row exists. The store's
//!   list/read paths are owner-scoped; the mutating paths take an id alone, so
//!   [`WebSessionGateway::ensure_owner`] checks before each of them.

use std::sync::Arc;

use {
    axum::{
        Router,
        extract::State,
        http::Request,
        response::{IntoResponse, Response},
        routing::post,
    },
    leptos::prelude::provide_context,
    odysseus_store::sessions::{NewSession, SessionMeta, SessionStore},
    odysseus_ui::sessions::{GatewayFuture, SessionError, SessionGateway, SessionView},
};

use crate::{
    AppState,
    identity::{AuthContext, owner_matches},
    routes::{RouteClock, SystemClock},
};

/// The chat scope every session route requires of a delegated credential.
const CHAT_SCOPE: &str = "chat";

/// The real [`SessionGateway`], backed by the owner-scoped store.
#[derive(Debug, Clone)]
pub struct WebSessionGateway {
    /// The process-wide session store (its cache is shared across requests).
    sessions: SessionStore,
    /// The resolved owner. Empty means auth is disabled, which the store
    /// interprets as "every owner" — the documented Python behaviour.
    owner: String,
    /// Injected clock, so creation and rename timestamps are deterministic.
    clock: Arc<dyn RouteClock>,
}

impl WebSessionGateway {
    /// Builds a gateway for one request's identity.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError`] when a delegated credential lacks the chat
    /// scope: a token must not silently inherit interactive session access.
    pub fn new(
        auth: &AuthContext,
        sessions: SessionStore,
        clock: Arc<dyn RouteClock>,
    ) -> Result<Self, SessionError> {
        auth.require_api_token_scope_named(CHAT_SCOPE)
            .map_err(store_error)?;
        Ok(Self {
            sessions,
            owner: auth.effective_user().unwrap_or_default().to_owned(),
            clock,
        })
    }

    /// Builds a gateway from the process state and a request's identity.
    ///
    /// The convenience entry point used by the server-function handler and by
    /// the SSR context provider.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::new`]'s delegated-credential rejection.
    pub fn from_state(auth: &AuthContext, state: &AppState) -> Result<Self, SessionError> {
        Self::new(auth, state.sessions.clone(), Arc::new(SystemClock))
    }

    /// Checks that `id` names a session the caller owns.
    ///
    /// A missing row and a foreign row produce the same error, so the caller
    /// cannot use this as a row-existence oracle (`AGENTS.md` §7).
    ///
    /// # Errors
    ///
    /// Returns a "session not found" error when the row is absent or belongs
    /// to somebody else.
    async fn ensure_owner(&self, id: &str) -> Result<(), SessionError> {
        let meta = self
            .sessions
            .get(id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| SessionError::new("session not found"))?;
        if !owner_matches(Some(meta.owner.as_ref()), &self.owner) {
            return Err(SessionError::new("session not found"));
        }
        Ok(())
    }

    /// The current time as the epoch-seconds `f64` the store writes.
    ///
    /// Epoch seconds are far below `f64`'s exact-integer range, so the cast is
    /// lossless in practice even though the types do not say so.
    fn now(&self) -> f64 {
        #[expect(
            clippy::cast_precision_loss,
            reason = "epoch seconds are far below f64's 53-bit exact integer range"
        )]
        let seconds = self.clock.now_secs() as f64;
        seconds
    }

    /// Maps a store row into the UI's transport-neutral view.
    fn to_view(meta: SessionMeta) -> SessionView {
        let last_activity = if meta.last_message_at > 0.0 {
            meta.last_message_at
        } else {
            meta.updated.max(meta.created)
        };
        SessionView {
            id: meta.id.into_string(),
            name: meta.name.into_string(),
            folder: meta.folder.into_string(),
            important: meta.is_important,
            archived: meta.archived,
            message_count: meta.message_count,
            last_activity,
            model: meta.model.into_string(),
        }
    }

    /// The most recent row, for returning a freshly created session.
    ///
    /// # Errors
    ///
    /// Returns a "not found" error when the insert did not land (which would
    /// itself be a store error reported before this point).
    async fn view_of(&self, id: &str) -> Result<SessionView, SessionError> {
        let meta = self
            .sessions
            .get(id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| SessionError::new("session not found"))?;
        Ok(Self::to_view(meta))
    }
}

impl SessionGateway for WebSessionGateway {
    fn list(&self) -> GatewayFuture<'_, Vec<SessionView>> {
        Box::pin(async move {
            let items = self
                .sessions
                .list_enriched(&self.owner)
                .await
                .map_err(store_error)?;
            Ok(items
                .into_iter()
                .map(|item| Self::to_view(item.meta))
                .filter(|view| !view.archived)
                .collect())
        })
    }

    fn create(&self, name: String, folder: String) -> GatewayFuture<'_, SessionView> {
        Box::pin(async move {
            let id = crate::routes::new_uuid().map_err(store_error)?;
            let new = NewSession {
                id: id.clone(),
                name,
                endpoint_url: String::new(),
                model: String::new(),
                owner: self.owner.clone(),
                rag: false,
                now: self.now(),
            };
            self.sessions.create(new).await.map_err(store_error)?;
            if !folder.is_empty() {
                let changed = self
                    .sessions
                    .set_folder(&id, &self.owner, Some(&folder), self.now())
                    .await
                    .map_err(store_error)?;
                if changed == 0 {
                    return Err(SessionError::new("session not found"));
                }
            }
            self.view_of(&id).await
        })
    }

    fn rename(&self, id: String, name: String) -> GatewayFuture<'_, ()> {
        Box::pin(async move {
            self.ensure_owner(&id).await?;
            self.sessions
                .rename(&id, &name, self.now())
                .await
                .map_err(store_error)
        })
    }

    fn set_archived(&self, id: String, archived: bool) -> GatewayFuture<'_, ()> {
        Box::pin(async move {
            self.ensure_owner(&id).await?;
            self.sessions
                .set_archived(&id, archived, self.now())
                .await
                .map_err(store_error)
        })
    }

    fn delete(&self, id: String) -> GatewayFuture<'_, ()> {
        Box::pin(async move {
            self.ensure_owner(&id).await?;
            let removed = self.sessions.delete(&id).await.map_err(store_error)?;
            if removed == 0 {
                return Err(SessionError::new("session not found"));
            }
            Ok(())
        })
    }

    fn set_important(&self, id: String, important: bool) -> GatewayFuture<'_, ()> {
        Box::pin(async move {
            self.ensure_owner(&id).await?;
            self.sessions
                .set_important(&id, important, self.now())
                .await
                .map_err(store_error)
        })
    }

    fn set_folder(&self, id: String, folder: String) -> GatewayFuture<'_, ()> {
        Box::pin(async move {
            let value = if folder.is_empty() {
                None
            } else {
                Some(folder.as_str())
            };
            let changed = self
                .sessions
                .set_folder(&id, &self.owner, value, self.now())
                .await
                .map_err(store_error)?;
            if changed == 0 {
                return Err(SessionError::new("session not found"));
            }
            Ok(())
        })
    }
}

/// Keep store internals (SQLite text, absolute paths) out of browser errors.
///
/// `StoreError::Io` renders an absolute filesystem path, so forwarding
/// `to_string()` to a client would disclose the install layout. The detail
/// stays in the server log; the client gets a fixed, actionable message.
fn store_error(error: impl std::fmt::Display) -> SessionError {
    tracing::error!(error = %error, "session store operation failed");
    SessionError::new("the session operation could not be completed")
}

/// Provides a request's gateway in Leptos context so the UI's `#[server]`
/// function bodies can reach it.
///
/// Called from both handlers that need it — the SSR renderer and the
/// server-function handler — with the same request identity, exactly as
/// `leptos_axum` documents for context-provided server functions.
///
/// # Errors
///
/// Returns the authorization failure when the request identity cannot use
/// the session store. Callers must log it; dropping it would make a missing
/// gateway look like a build/configuration error to the client.
pub fn provide_session_gateway(auth: &AuthContext, state: &AppState) -> Result<(), SessionError> {
    let gateway = WebSessionGateway::from_state(auth, state)?;
    provide_context(Arc::new(gateway) as Arc<dyn SessionGateway>);
    Ok(())
}

/// The Axum routes for the UI's Leptos server functions.
///
/// The UI declares its functions under the `/api/ui` prefix; mounting the
/// handler here is what makes hydration's POSTs reach the real store. The
/// `additional_context` closure supplies the gateway built from the request's
/// identity and the process state.
pub fn routes() -> Router<AppState> {
    Router::new().route("/api/ui/{*fn_name}", post(server_fn_handler))
}

/// Runs a Leptos server-function request with a per-request gateway in context.
async fn server_fn_handler(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    request: Request<axum::body::Body>,
) -> Response {
    let gateway = match WebSessionGateway::from_state(&auth, &state) {
        Ok(gateway) => Some(Arc::new(gateway) as Arc<dyn SessionGateway>),
        Err(error) => {
            tracing::warn!(error = %error.message, "session server fn denied by gateway policy");
            None
        }
    };
    let context = move || {
        if let Some(gateway) = &gateway {
            provide_context(Arc::clone(gateway));
        }
    };
    leptos_axum::handle_server_fns_with_context(context, request)
        .await
        .into_response()
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        odysseus_store::{Store, api_tokens::Scope},
    };

    /// A fixed clock keeps created/renamed timestamps deterministic.
    #[derive(Debug, Clone, Copy)]
    struct FixedClock(u64);

    impl RouteClock for FixedClock {
        fn now_secs(&self) -> u64 {
            self.0
        }
    }

    fn setup() -> (SessionStore, Arc<dyn RouteClock>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path().join("app.db"));
        store.migrate().expect("migrate");
        (
            SessionStore::new(store),
            Arc::new(FixedClock(1_700_000_000)),
            dir,
        )
    }

    fn gateway(
        sessions: SessionStore,
        clock: Arc<dyn RouteClock>,
        owner: &str,
    ) -> WebSessionGateway {
        WebSessionGateway {
            sessions,
            owner: owner.to_owned(),
            clock,
        }
    }

    #[tokio::test]
    async fn create_then_read_back_exact_values() {
        let (sessions, clock, _dir) = setup();
        let gw = gateway(sessions, clock, "alice");
        let created = gw
            .create(String::from("Project Aphrodite"), String::from("work"))
            .await
            .expect("create");
        assert_eq!(created.name, "Project Aphrodite");
        assert_eq!(created.folder, "work");
        assert!(!created.important);
        assert!(!created.archived);

        let listed = gw.list().await.expect("list");
        assert_eq!(listed.len(), 1, "only the owner's session is listed");
        assert_eq!(listed[0], created);
    }

    #[tokio::test]
    async fn all_mutations_are_owner_isolated() {
        let (store_sessions, clock, _dir) = setup();
        let alice = gateway(store_sessions.clone(), clock.clone(), "alice");
        let bob = gateway(store_sessions, clock, "bob");

        let created = alice
            .create(String::from("Alice only"), String::new())
            .await
            .expect("create");
        assert!(
            bob.list().await.expect("bob list").is_empty(),
            "Bob sees no rows"
        );

        for result in [
            bob.rename(created.id.clone(), String::from("stolen")).await,
            bob.set_archived(created.id.clone(), true).await,
            bob.delete(created.id.clone()).await,
            bob.set_important(created.id.clone(), true).await,
            bob.set_folder(created.id.clone(), String::from("stolen"))
                .await,
        ] {
            assert_eq!(result.unwrap_err().message, "session not found");
        }
        // The row is unchanged after every attempted cross-owner mutation.
        let still = alice.list().await.expect("alice list");
        assert_eq!(still.len(), 1);
        assert_eq!(still[0].name, "Alice only");
        assert_eq!(still[0].folder, "");
        assert!(!still[0].archived);
        assert!(!still[0].important);
    }

    #[tokio::test]
    async fn a_shared_row_is_not_reachable_by_a_named_owner() {
        let (sessions, clock, _dir) = setup();
        // A row with no owner is "shared": the strict single-session rule says
        // a named owner may not reach it.
        let id = String::from("shared-1");
        sessions
            .create(NewSession {
                id: id.clone(),
                name: String::from("Shared"),
                endpoint_url: String::new(),
                model: String::new(),
                owner: String::new(),
                rag: false,
                now: 1.0,
            })
            .await
            .expect("create shared");
        let gw = gateway(sessions, clock, "alice");
        assert_eq!(
            gw.rename(id, String::from("hijack"))
                .await
                .unwrap_err()
                .message,
            "session not found"
        );
    }

    #[tokio::test]
    async fn archiving_removes_a_session_from_the_list_but_keeps_the_row() {
        let (sessions, clock, _dir) = setup();
        let gw = gateway(sessions.clone(), clock, "alice");
        let created = gw
            .create(String::from("To archive"), String::new())
            .await
            .expect("create");
        gw.set_archived(created.id.clone(), true)
            .await
            .expect("archive");
        let listed = gw.list().await.expect("list");
        assert_eq!(listed, Vec::new());
        let meta: Option<SessionMeta> = sessions.get(&created.id).await.expect("get");
        assert!(meta.expect("row survives").archived);
    }

    #[tokio::test]
    async fn a_delegated_credential_without_chat_scope_is_denied() {
        let (sessions, clock, _dir) = setup();
        let auth = AuthContext::bearer(
            "token-id",
            "alice",
            Box::new([Scope::parse("todos:read").expect("valid scope")]),
        );
        assert!(
            WebSessionGateway::new(&auth, sessions, clock).is_err(),
            "a delegated token without the chat scope must not get session access"
        );
    }

    /// The production `App`, driven through `oneshot`, must put a real
    /// store-backed session in the first server-rendered document.
    ///
    /// The only test-local piece is the gateway context injection: `ui_shell`
    /// already provides the nonce and the request identity the same way, so
    /// this exercises the real component, the real server-function body and
    /// the real store — no mocks.
    #[tokio::test]
    async fn ssr_document_contains_a_real_session_from_the_store() {
        use {
            axum::body::Body, http::Request, http_body_util::BodyExt, odysseus_ui::Nonce,
            tower::ServiceExt,
        };

        // SSR spawns reactive futures; the production binary installs a tokio
        // executor at startup, a test must do the same.
        let _ = any_spawner::Executor::init_tokio();

        let (sessions, clock, _dir) = setup();
        let gw = gateway(sessions.clone(), clock, "alice");
        let created = gw
            .create(String::from("SSR Visible Session"), String::new())
            .await
            .expect("create");
        assert_eq!(created.name, "SSR Visible Session");

        let shared: Arc<dyn SessionGateway> = Arc::new(gw);
        let context = move || {
            provide_context(Arc::clone(&shared));
            provide_context(Nonce(String::from("test-nonce")));
        };
        let render = leptos_axum::render_app_to_stream_with_context(context, odysseus_ui::App);

        let router = axum::Router::new().fallback(move |request: Request<Body>| {
            let render = render.clone();
            async move { render(request).await }
        });
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/sessions")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("oneshot");
        assert!(response.status().is_success(), "SSR must succeed");
        let body = response.into_body().collect().await.expect("collect body");
        let html = String::from_utf8(body.to_bytes().to_vec()).expect("utf8 document");
        assert!(
            html.contains("SSR Visible Session"),
            "the server-rendered document must contain the real session; got: {html}"
        );
        assert!(
            html.contains("data-testid=\"session-list\""),
            "the session list must be rendered on first paint; got: {html}"
        );
    }

    #[test]
    fn server_fn_routes_are_declared_under_the_ui_prefix() {
        // The route table itself is type-checked by `routes()`; this asserts the
        // prefix the UI's `#[server]` functions POST to cannot drift silently.
        let _router = routes();
        let source = include_str!("sessions.rs");
        assert!(source.contains("\"/api/ui/{*fn_name}\""));
    }
}
