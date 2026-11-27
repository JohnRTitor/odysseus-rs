//! The session list: view model, pure list-shaping logic, and the Leptos UI.
//!
//! **Boundary** (`AGENTS.md` §8): this module never touches the store, SQL, or
//! an HTTP client. All data enters through the [`server_fn`] declarations in
//! this file, whose server bodies delegate to a [`SessionGateway`] provided in
//! Leptos context by `odysseus-web`. That indirection is what keeps
//! `odysseus-ui` free of a dependency on `odysseus-web`: the web crate already
//! depends on this one for SSR, so a reverse dependency would be a cycle.
//!
//! The pure functions here (folding, paging, clipping, skeleton sizing) are the
//! port of `static/js/sessions.js` and are unit-tested independently of any
//! component or store. `REWRITE_PLAN.md` §9 is honoured: controls whose slice
//! is not ported render **disabled with an honest reason**, never as stubs.

#![expect(
    missing_docs,
    reason = "Leptos's server_fn and component macros generate argument/prop structs with undocumented fields"
)]

use std::{fmt, future::Future, pin::Pin, sync::Arc};

use {
    leptos::prelude::*,
    serde::{Deserialize, Serialize},
};

/// Maximum sessions shown in the sidebar before "Show N more" (`sessions.js:25`).
pub const SIDEBAR_MAX_VISIBLE: usize = 10;

/// Maximum sessions shown inside one folder before that folder's own
/// "Show N more" (`sessions.js:26`).
pub const FOLDER_MAX_VISIBLE: usize = 5;

/// History text beyond this length is clipped for on-screen display
/// (`sessions.js:20`).
pub const HISTORY_DISPLAY_CHAR_LIMIT: usize = 160_000;

/// Characters preserved from the *end* of a clipped transcript
/// (`sessions.js:21`).
pub const HISTORY_DISPLAY_TAIL_CHARS: usize = 20_000;

/// History messages fetched per page on a viewport at most 768 px wide
/// (`sessions.js:22`).
pub const HISTORY_PAGE_LIMIT_MOBILE: usize = 8;

/// History messages fetched per page on a wider viewport (`sessions.js:23`).
pub const HISTORY_PAGE_LIMIT_DESKTOP: usize = 24;

/// Viewport width at or below which the mobile page size applies
/// (`sessions.js:119`).
pub const MOBILE_BREAKPOINT_PX: u32 = 768;

/// Session-storage key holding the ids of incognito sessions
/// (`sessions.js:32`). Distinct from the `localStorage` favourites key on
/// purpose: incognito state must not survive the browser session.
pub const INCOGNITO_STORAGE_KEY: &str = "ody-incognito-sessions";

/// Reason shown for a control whose server slice has not been ported.
///
/// `REWRITE_PLAN.md` §9 distinguishes "not yet migrated" from "removed"; the
/// controls that use this are genuinely not migrated yet.
pub const NOT_BUILT_REASON: &str = "Not yet wired into the Rust app's session UI (Phase 1)";

/// A session as the list displays it.
///
/// A plain serde value, not a store type: this is the boundary DTO that the
/// gateway returns and that the `#[server]` functions serialise. Keeping it in
/// this crate means neither side of the transport depends on the other's
/// internal types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionView {
    /// Primary key.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Folder assignment; empty when unfiled.
    pub folder: String,
    /// Whether the session is pinned/favourite.
    pub important: bool,
    /// Whether the session is archived.
    pub archived: bool,
    /// Authoritative message count.
    pub message_count: i64,
    /// Last-activity timestamp, in epoch seconds. Drives ordering.
    pub last_activity: f64,
    /// Model used by the session, shown as metadata.
    pub model: String,
}

/// An error reported by a session gateway operation.
///
/// A serialisable message rather than a store error type, so it can cross the
/// server-function boundary without leaking store internals into the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionError {
    /// A human-readable reason the operation failed.
    pub message: String,
}

impl SessionError {
    /// Builds an error from a displayable reason.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SessionError {}

/// The boxed future returned by every [`SessionGateway`] method.
///
/// A trait object rather than a generic so the gateway can be handed around as
/// `Arc<dyn SessionGateway>` in Leptos context without a cycle through the web
/// crate.
pub type GatewayFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SessionError>> + Send + 'a>>;

/// The data boundary the UI reads and mutates.
///
/// Implemented in `odysseus-web`, where the owner-scoped store lives. The UI
/// only ever sees this trait, so no store type crosses into this crate.
pub trait SessionGateway: fmt::Debug + Send + Sync {
    /// Lists the current owner's non-archived sessions.
    fn list(&self) -> GatewayFuture<'_, Vec<SessionView>>;

    /// Creates a session with the given name and folder.
    fn create(&self, name: String, folder: String) -> GatewayFuture<'_, SessionView>;

    /// Renames a session.
    fn rename(&self, id: String, name: String) -> GatewayFuture<'_, ()>;

    /// Sets a session's archived flag.
    fn set_archived(&self, id: String, archived: bool) -> GatewayFuture<'_, ()>;

    /// Deletes a session.
    fn delete(&self, id: String) -> GatewayFuture<'_, ()>;

    /// Sets a session's favourite/important flag.
    fn set_important(&self, id: String, important: bool) -> GatewayFuture<'_, ()>;

    /// Moves a session into a folder (empty name unfiled it).
    fn set_folder(&self, id: String, folder: String) -> GatewayFuture<'_, ()>;
}

/// A folder name and the sessions inside it, after applying the visible cap.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderGroup {
    /// The folder's name.
    pub name: String,
    /// Sessions in this folder, in display order.
    pub sessions: Vec<SessionView>,
    /// Whether more sessions are hidden behind the folder's "Show more".
    pub has_more: bool,
}

/// The shaped sidebar: favourites first, then folders, then unfiled sessions.
#[derive(Debug, Clone, PartialEq)]
pub struct SidebarShape {
    /// Pinned sessions, at the top.
    pub favourites: Vec<SessionView>,
    /// File folders, each capped at [`FOLDER_MAX_VISIBLE`].
    pub folders: Vec<FolderGroup>,
    /// Sessions with no folder assignment.
    pub unfiled: Vec<SessionView>,
    /// Sessions hidden by [`SIDEBAR_MAX_VISIBLE`] at the top level.
    pub hidden_count: usize,
}

/// Orders sessions by last activity, newest first, with favourites promoted.
///
/// Mirrors `sessions.js`: favourites form a pinned block, the rest sort by the
/// last real message (`last_activity`), with the id as a stable tie-break so
/// equal timestamps never produce an order that changes between renders.
#[must_use]
pub fn order_sessions(mut sessions: Vec<SessionView>) -> Vec<SessionView> {
    sessions.sort_by(|a, b| {
        b.last_activity
            .total_cmp(&a.last_activity)
            .then_with(|| b.id.cmp(&a.id))
    });
    sessions.sort_by_key(|s| !s.important);
    sessions
}

/// Applies the sidebar's two visibility caps: ten sessions overall, five per
/// folder (`SIDEBAR_MAX_VISIBLE` / `FOLDER_MAX_VISIBLE`).
///
/// `show_all` is the toggled "Show N more" state: when true the top-level cap
/// is lifted but the per-folder cap is not, exactly as the Python does it.
/// The active session is always kept visible even when it falls beyond the
/// cap, so the selection is never silently lost.
#[must_use]
pub fn shape_sidebar(
    sessions: Vec<SessionView>,
    active_id: Option<&str>,
    show_all: bool,
) -> SidebarShape {
    let ordered = order_sessions(sessions);
    let total = ordered.len();

    let visible: Vec<SessionView> = if show_all {
        ordered
    } else {
        let mut visible: Vec<SessionView> =
            ordered.iter().take(SIDEBAR_MAX_VISIBLE).cloned().collect();
        if let Some(active) = active_id
            && let Some(position) = ordered.iter().position(|s| s.id == active)
            && position >= SIDEBAR_MAX_VISIBLE
            && let Some(session) = ordered.get(position)
        {
            visible.push(session.clone());
        }
        visible
    };

    let hidden_count = if show_all {
        0
    } else {
        total.saturating_sub(SIDEBAR_MAX_VISIBLE)
    };

    let favourites = visible
        .iter()
        .filter(|s| s.important)
        .cloned()
        .collect::<Vec<_>>();

    // Folder names in first-seen order, which after `order_sessions` is by
    // most-recently-active session — matching the Python's insertion order.
    let mut folder_names: Vec<String> = Vec::new();
    for session in &visible {
        if !session.folder.is_empty() && !folder_names.iter().any(|name| name == &session.folder) {
            folder_names.push(session.folder.clone());
        }
    }

    let folders = folder_names
        .into_iter()
        .map(|name| {
            let members: Vec<SessionView> = visible
                .iter()
                .filter(|s| s.folder == name)
                .cloned()
                .collect();
            let has_more = members.len() > FOLDER_MAX_VISIBLE;
            FolderGroup {
                name,
                sessions: members.into_iter().take(FOLDER_MAX_VISIBLE).collect(),
                has_more,
            }
        })
        .collect();

    let unfiled = visible
        .into_iter()
        .filter(|s| s.folder.is_empty() && !s.important)
        .collect();

    SidebarShape {
        favourites,
        folders,
        unfiled,
        hidden_count,
    }
}

/// Number of history messages to request for a viewport `width_px` wide
/// (`sessions.js:119`).
#[must_use]
pub const fn history_page_limit(width_px: u32) -> usize {
    if width_px <= MOBILE_BREAKPOINT_PX {
        HISTORY_PAGE_LIMIT_MOBILE
    } else {
        HISTORY_PAGE_LIMIT_DESKTOP
    }
}

/// Number of skeleton bubbles to paint for a viewport `height_px` tall
/// (`sessions.js:69`): `max(8, min(16, ceil(height / 86)))`.
#[must_use]
pub fn skeleton_bubble_count(height_px: u32) -> usize {
    const BUBBLE_HEIGHT_PX: u32 = 86;
    let scaled = height_px.div_ceil(BUBBLE_HEIGHT_PX) as usize;
    scaled.clamp(8, 16)
}

/// Clips a transcript for display, preserving the first 140 000 and the last
/// 20 000 characters with an explicit omission marker (`sessions.js:94-109`).
///
/// Returns the original text unchanged when it is within the limit. The
/// marker is plain text so it needs no inline styling and survives CSP.
#[must_use]
pub fn clip_history(text: &str) -> String {
    let units = text.encode_utf16().count();
    if units <= HISTORY_DISPLAY_CHAR_LIMIT {
        return text.to_owned();
    }
    let head_units = HISTORY_DISPLAY_CHAR_LIMIT - HISTORY_DISPLAY_TAIL_CHARS;
    let head_end = byte_for_utf16_unit(text, head_units);
    let tail_units = HISTORY_DISPLAY_TAIL_CHARS;
    let tail_start = byte_for_utf16_unit(text, units.saturating_sub(tail_units));
    let omitted = units
        .saturating_sub(count_utf16(&text[..head_end]))
        .saturating_sub(count_utf16(&text[tail_start..]));
    let omitted = group_thousands(omitted);
    format!(
        "> Large message display clipped ({omitted} characters omitted). Full content remains stored in chat history/export.\n\n{}\n\n```text\n[... {omitted} characters omitted from on-screen history render ...]\n```\n\n{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

/// Byte offset of a UTF-16 code-unit index, rounded down to a char boundary.
/// JS counts `String.length` in UTF-16 units; a boundary inside a surrogate
/// pair cannot be represented in a Rust `String`, so we use the char start.
fn byte_for_utf16_unit(text: &str, unit: usize) -> usize {
    let mut seen = 0;
    for (byte, ch) in text.char_indices() {
        if seen == unit {
            return byte;
        }
        seen += ch.len_utf16();
        if seen > unit {
            return byte;
        }
    }
    text.len()
}

fn count_utf16(text: &str) -> usize {
    text.encode_utf16().count()
}

/// JS `toLocaleString()` for the default (en-US) locale used by the source.
fn group_thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Parses the JSON list of incognito session ids kept in `sessionStorage`.
///
/// A malformed value is treated as an empty list, matching the Python's
/// `try/catch` (`sessions.js:255`).
#[must_use]
pub fn incognito_ids_from_json(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

/// Serialises incognito session ids for `sessionStorage`.
#[must_use]
pub fn incognito_ids_to_json(ids: &[String]) -> String {
    serde_json::to_string(ids).unwrap_or_else(|_| String::from("[]"))
}

/// Adds an id to the incognito set, keeping the order stable.
#[must_use]
pub fn mark_incognito(mut ids: Vec<String>, id: &str) -> Vec<String> {
    if !ids.iter().any(|existing| existing == id) {
        ids.push(id.to_owned());
    }
    ids
}

/// Keeps only the active incognito session, deleting the rest on next load
/// (`sessions.js:264-269`).
#[must_use]
pub fn retain_active_incognito(mut ids: Vec<String>, active_id: &str) -> Vec<String> {
    ids.retain(|id| id == active_id);
    ids
}

/// Reads the gateway from Leptos context.
///
/// `odysseus-web` provides one per request: it is built from the real
/// `SessionStore` and the authenticated owner. When absent (an unconfigured
/// render) callers get an error rather than empty data, so a missing gateway
/// can never masquerade as "no sessions".
///
/// # Errors
///
/// Returns a server error when no gateway was provided in context.
pub fn gateway() -> Result<Arc<dyn SessionGateway>, ServerFnError> {
    use_context::<Arc<dyn SessionGateway>>()
        .ok_or_else(|| ServerFnError::new("session data is not available in this build"))
}

/// Browser-side incognito session tracking, backed by `sessionStorage`.
///
/// The Python keeps incognito ids in `sessionStorage` (`sessions.js:32`) rather
/// than `localStorage`, so they disappear with the browsing session. The small
/// JS shim is generated into the wasm-bindgen bundle — an external script under
/// `/pkg`, which the CSP allows — rather than inlined into the document, so it
/// needs no nonce and never trips `script-src`.
#[cfg(feature = "hydrate")]
mod incognito_storage {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen(inline_js = r#"
        export function odysseus_session_storage_get(key) {
            try { return globalThis.sessionStorage.getItem(key) || ''; }
            catch (_) { return ''; }
        }
        export function odysseus_session_storage_set(key, value) {
            try { globalThis.sessionStorage.setItem(key, value); }
            catch (_) { /* storage can be disabled; incognito then lasts this page load */ }
        }
    "#)]
    extern "C" {
        fn odysseus_session_storage_get(key: &str) -> String;
        fn odysseus_session_storage_set(key: &str, value: &str);
    }

    /// Reads the incognito ids from `sessionStorage`.
    pub(super) fn read() -> Vec<String> {
        super::incognito_ids_from_json(&odysseus_session_storage_get(super::INCOGNITO_STORAGE_KEY))
    }

    /// Writes the incognito ids to `sessionStorage`.
    pub(super) fn write(ids: &[String]) {
        odysseus_session_storage_set(
            super::INCOGNITO_STORAGE_KEY,
            &super::incognito_ids_to_json(ids),
        );
    }
}

/// Records a session id as incognito in the browser's `sessionStorage`.
///
/// On a non-hydrating build this is a no-op: there is no `sessionStorage` to
/// write to.
pub fn mark_incognito_session(id: &str) {
    #[cfg(feature = "hydrate")]
    {
        let ids = incognito_storage::read();
        incognito_storage::write(&mark_incognito(ids, id));
    }
    #[cfg(not(feature = "hydrate"))]
    let _ = id;
}

/// Reads the incognito session ids, empty off the browser.
#[must_use]
pub fn incognito_ids() -> Vec<String> {
    #[cfg(feature = "hydrate")]
    {
        incognito_storage::read()
    }
    #[cfg(not(feature = "hydrate"))]
    {
        Vec::new()
    }
}

/// Deletes stale incognito sessions, keeping only the active one
/// (`sessions.js:264-269`), then reports the surviving ids.
///
/// # Errors
///
/// Propagates a delete failure rather than leaving a dead id in storage.
#[cfg_attr(
    not(any(feature = "ssr", feature = "hydrate")),
    expect(
        clippy::unused_async,
        reason = "the no-render-target build has no server function to await"
    )
)]
pub async fn cleanup_incognito(active_id: &str) -> Result<Vec<String>, ServerFnError> {
    let ids = incognito_ids();
    let survivors = retain_active_incognito(ids.clone(), active_id);
    #[cfg(any(feature = "ssr", feature = "hydrate"))]
    {
        for id in ids.iter().filter(|id| id.as_str() != active_id) {
            call_delete(id.clone()).await?;
        }
    }
    #[cfg(feature = "hydrate")]
    {
        incognito_storage::write(&survivors);
    }
    Ok(survivors)
}

/// The Leptos server-function transport.
///
/// Compiled only when this crate is built for a render target. The plain
/// `cargo clippy -p odysseus-ui` build has no render target, so the generated
/// client stubs (and the awaits-free lint they trigger) are absent there.
#[cfg(any(feature = "ssr", feature = "hydrate"))]
pub mod transport {
    use {
        super::SessionView,
        leptos::prelude::{ServerFnError, server},
    };
    // The wasm client stub generated by `#[server]` never calls the local
    // executor, so `gateway` is only referenced on non-wasm targets (AGENTS.md
    // §3: fix warnings at the cause, never silence them). Gating on the feature
    // would break `--all-features`, which enables both `ssr` and `hydrate`.
    #[cfg(not(target_arch = "wasm32"))]
    use super::gateway;

    /// Lists the owner's sessions through the injected gateway.
    #[server(ListSessions, "/api/ui")]
    #[cfg_attr(
        all(feature = "hydrate", target_arch = "wasm32"),
        expect(
            clippy::unused_async_trait_impl,
            reason = "the wasm client stub generated by server_fn is async but contains no await"
        )
    )]
    pub async fn list_sessions() -> Result<Vec<SessionView>, ServerFnError> {
        gateway()?.list().await.map_err(ServerFnError::new)
    }

    /// Creates a session through the injected gateway.
    #[server(CreateSession, "/api/ui")]
    #[cfg_attr(
        all(feature = "hydrate", target_arch = "wasm32"),
        expect(
            clippy::unused_async_trait_impl,
            reason = "the wasm client stub generated by server_fn is async but contains no await"
        )
    )]
    pub async fn create_session(
        name: String,
        folder: String,
    ) -> Result<SessionView, ServerFnError> {
        gateway()?
            .create(name, folder)
            .await
            .map_err(ServerFnError::new)
    }

    /// Renames a session through the injected gateway.
    #[server(RenameSession, "/api/ui")]
    #[cfg_attr(
        all(feature = "hydrate", target_arch = "wasm32"),
        expect(
            clippy::unused_async_trait_impl,
            reason = "the wasm client stub generated by server_fn is async but contains no await"
        )
    )]
    pub async fn rename_session(id: String, name: String) -> Result<(), ServerFnError> {
        gateway()?
            .rename(id, name)
            .await
            .map_err(ServerFnError::new)
    }

    /// Archives or restores a session through the injected gateway.
    #[server(ArchiveSession, "/api/ui")]
    #[cfg_attr(
        all(feature = "hydrate", target_arch = "wasm32"),
        expect(
            clippy::unused_async_trait_impl,
            reason = "the wasm client stub generated by server_fn is async but contains no await"
        )
    )]
    pub async fn archive_session(id: String, archived: bool) -> Result<(), ServerFnError> {
        gateway()?
            .set_archived(id, archived)
            .await
            .map_err(ServerFnError::new)
    }

    /// Deletes a session through the injected gateway.
    #[server(DeleteSession, "/api/ui")]
    #[cfg_attr(
        all(feature = "hydrate", target_arch = "wasm32"),
        expect(
            clippy::unused_async_trait_impl,
            reason = "the wasm client stub generated by server_fn is async but contains no await"
        )
    )]
    pub async fn delete_session(id: String) -> Result<(), ServerFnError> {
        gateway()?.delete(id).await.map_err(ServerFnError::new)
    }

    /// Favourites or unfavourites a session through the injected gateway.
    #[server(FavoriteSession, "/api/ui")]
    #[cfg_attr(
        all(feature = "hydrate", target_arch = "wasm32"),
        expect(
            clippy::unused_async_trait_impl,
            reason = "the wasm client stub generated by server_fn is async but contains no await"
        )
    )]
    pub async fn favorite_session(id: String, important: bool) -> Result<(), ServerFnError> {
        gateway()?
            .set_important(id, important)
            .await
            .map_err(ServerFnError::new)
    }

    /// Moves a session into a folder through the injected gateway.
    #[server(MoveSession, "/api/ui")]
    #[cfg_attr(
        all(feature = "hydrate", target_arch = "wasm32"),
        expect(
            clippy::unused_async_trait_impl,
            reason = "the wasm client stub generated by server_fn is async but contains no await"
        )
    )]
    pub async fn move_session(id: String, folder: String) -> Result<(), ServerFnError> {
        gateway()?
            .set_folder(id, folder)
            .await
            .map_err(ServerFnError::new)
    }
}

/// Calls the list server function on a render target.
#[cfg_attr(
    not(any(feature = "ssr", feature = "hydrate")),
    expect(
        clippy::unused_async,
        reason = "the no-render-target fallback has no await; the render-target build does"
    )
)]
async fn call_list() -> Result<Vec<SessionView>, ServerFnError> {
    #[cfg(any(feature = "ssr", feature = "hydrate"))]
    {
        transport::list_sessions().await
    }
    #[cfg(not(any(feature = "ssr", feature = "hydrate")))]
    {
        Err(ServerFnError::new(
            "sessions require the ssr or hydrate feature",
        ))
    }
}

/// Calls the create server function on a render target.
#[cfg_attr(
    not(any(feature = "ssr", feature = "hydrate")),
    expect(
        clippy::unused_async,
        reason = "the no-render-target fallback has no await; the render-target build does"
    )
)]
async fn call_create(name: String, folder: String) -> Result<SessionView, ServerFnError> {
    #[cfg(any(feature = "ssr", feature = "hydrate"))]
    {
        transport::create_session(name, folder).await
    }
    #[cfg(not(any(feature = "ssr", feature = "hydrate")))]
    {
        let _ = (name, folder);
        Err(ServerFnError::new(
            "sessions require the ssr or hydrate feature",
        ))
    }
}

/// Calls the favourite server function on a render target.
#[cfg_attr(
    not(any(feature = "ssr", feature = "hydrate")),
    expect(
        clippy::unused_async,
        reason = "the no-render-target fallback has no await; the render-target build does"
    )
)]
async fn call_favorite(id: String, important: bool) -> Result<(), ServerFnError> {
    #[cfg(any(feature = "ssr", feature = "hydrate"))]
    {
        transport::favorite_session(id, important).await
    }
    #[cfg(not(any(feature = "ssr", feature = "hydrate")))]
    {
        let _ = (id, important);
        Err(ServerFnError::new(
            "sessions require the ssr or hydrate feature",
        ))
    }
}

/// Calls the rename server function on a render target.
#[cfg_attr(
    not(any(feature = "ssr", feature = "hydrate")),
    expect(
        clippy::unused_async,
        reason = "the no-render-target fallback has no await; the render-target build does"
    )
)]
async fn call_rename(id: String, name: String) -> Result<(), ServerFnError> {
    #[cfg(any(feature = "ssr", feature = "hydrate"))]
    {
        transport::rename_session(id, name).await
    }
    #[cfg(not(any(feature = "ssr", feature = "hydrate")))]
    {
        let _ = (id, name);
        Err(ServerFnError::new(
            "sessions require the ssr or hydrate feature",
        ))
    }
}

/// Calls the archive server function on a render target.
#[cfg_attr(
    not(any(feature = "ssr", feature = "hydrate")),
    expect(
        clippy::unused_async,
        reason = "the no-render-target fallback has no await; the render-target build does"
    )
)]
async fn call_archive(id: String, archived: bool) -> Result<(), ServerFnError> {
    #[cfg(any(feature = "ssr", feature = "hydrate"))]
    {
        transport::archive_session(id, archived).await
    }
    #[cfg(not(any(feature = "ssr", feature = "hydrate")))]
    {
        let _ = (id, archived);
        Err(ServerFnError::new(
            "sessions require the ssr or hydrate feature",
        ))
    }
}

/// Calls the delete server function on a render target.
#[cfg_attr(
    not(any(feature = "ssr", feature = "hydrate")),
    expect(
        clippy::unused_async,
        reason = "the no-render-target fallback has no await; the render-target build does"
    )
)]
async fn call_delete(id: String) -> Result<(), ServerFnError> {
    #[cfg(any(feature = "ssr", feature = "hydrate"))]
    {
        transport::delete_session(id).await
    }
    #[cfg(not(any(feature = "ssr", feature = "hydrate")))]
    {
        let _ = id;
        Err(ServerFnError::new(
            "sessions require the ssr or hydrate feature",
        ))
    }
}

/// The loading skeleton: fake bubbles sized to the viewport.
///
/// This is deliberately a *loading state*, not fake data: it renders only while
/// the real list resource is pending and carries `role="status"` / `aria-live`
/// exactly as the Python's `_paintSessionLoading` does. Every length is a
/// Tailwind class, never an inline `style=` (CSP).
#[expect(
    clippy::must_use_candidate,
    reason = "`#[component]` expands the function and does not carry a `#[must_use]` placed before it through"
)]
#[component]
pub fn Skeleton(viewport_height: u32) -> impl IntoView {
    let count = skeleton_bubble_count(viewport_height);
    let widths = ["w-[72%]", "w-[92%]", "w-[58%]", "w-[82%]"];
    view! {
        <div
            class="flex flex-col gap-3 animate-pulse"
            role="status"
            aria-live="polite"
            aria-label="Loading sessions"
            data-testid="session-skeleton"
        >
            {(0..count)
                .map(|i| {
                    let lines = match i % 4 {
                        1 => 2,
                        3 => 3,
                        _ => 4,
                    };
                    let side = if i % 2 == 0 { "is-ai" } else { "is-user" };
                    view! {
                        <div class="rounded-lg border border-white/10 p-3" data-side=side>
                            {(0..lines)
                                .map(|j| {
                                    let width = widths[(i + j) % widths.len()];
                                    view! { <div class=format!("h-3 rounded bg-white/10 {width}")></div> }
                                })
                                .collect_view()}
                        </div>
                    }
                })
                .collect_view()}
        </div>
    }
}

/// One interactive session row.
#[expect(
    clippy::must_use_candidate,
    reason = "`#[component]` expands the function and does not carry a `#[must_use]` placed before it through"
)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Leptos component props are owned values; the view consumes them reactively"
)]
#[component]
pub fn SessionRow(
    session: SessionView,
    reload: Callback<()>,
    on_error: Callback<String>,
) -> impl IntoView {
    let id = session.id.clone();
    let starred = session.important;
    let archived = session.archived;
    let (draft, set_draft) = signal(session.name.clone());
    let (id_favorite, id_rename, id_archive, id_delete) = (id.clone(), id.clone(), id.clone(), id);

    let on_favorite = move |_| {
        let id = id_favorite.clone();
        leptos::task::spawn_local(async move {
            match call_favorite(id, !starred).await {
                Ok(()) => reload.run(()),
                Err(error) => on_error.run(error.to_string()),
            }
        });
    };

    let on_rename = move |_| {
        let id = id_rename.clone();
        let name = draft.get();
        leptos::task::spawn_local(async move {
            match call_rename(id, name).await {
                Ok(()) => reload.run(()),
                Err(error) => on_error.run(error.to_string()),
            }
        });
    };

    let on_archive = move |_| {
        let id = id_archive.clone();
        leptos::task::spawn_local(async move {
            match call_archive(id, !archived).await {
                Ok(()) => reload.run(()),
                Err(error) => on_error.run(error.to_string()),
            }
        });
    };

    let on_delete = move |_| {
        let id = id_delete.clone();
        leptos::task::spawn_local(async move {
            match call_delete(id).await {
                Ok(()) => reload.run(()),
                Err(error) => on_error.run(error.to_string()),
            }
        });
    };

    view! {
        <li class="flex items-center gap-2 rounded px-2 py-1" data-testid="session-row">
            <input
                type="text"
                class="min-w-0 flex-1 rounded border border-white/10 bg-transparent px-1"
                aria-label="Session name"
                data-testid="session-name"
                prop:value=draft
                on:input=move |ev| set_draft.set(event_target_value(&ev))
            />
            <span class="text-xs opacity-60">{session.message_count}</span>
            <button type="button" class="px-1" aria-label="Favorite session" data-testid="session-favorite" on:click=on_favorite>
                {if starred { "★" } else { "☆" }}
            </button>
            <button type="button" class="px-1" aria-label="Rename session" data-testid="session-rename" on:click=on_rename>
                "Rename"
            </button>
            <button type="button" class="px-1" aria-label="Archive session" data-testid="session-archive" on:click=on_archive>
                "Archive"
            </button>
            <button type="button" class="px-1" aria-label="Delete session" data-testid="session-delete" on:click=on_delete>
                "Delete"
            </button>
        </li>
    }
}

/// Schedules the one-shot cleanup of incognito ids left by a previous page load.
fn schedule_incognito_cleanup(set_error: WriteSignal<Option<String>>) {
    let (done, set_done) = signal(false);
    Effect::new(move |_| {
        if done.get_untracked() {
            return;
        }
        set_done.set(true);
        #[cfg(feature = "hydrate")]
        leptos::task::spawn_local(async move {
            // With no active session selected on load, every id left in
            // storage belongs to a previous page load.
            if let Err(err) = cleanup_incognito("").await {
                set_error.set(Some(err.to_string()));
            }
        });
        #[cfg(not(feature = "hydrate"))]
        let _ = set_error;
    });
}

/// The full session sidebar: real data from the gateway, interactive controls,
/// and a disabled control for the operation this slice does not own.
#[expect(
    clippy::must_use_candidate,
    reason = "`#[component]` expands the function and does not carry a `#[must_use]` placed before it through"
)]
#[component]
pub fn SessionsPage() -> impl IntoView {
    let (error, set_error) = signal::<Option<String>>(None);
    let (incognito, set_incognito) = signal(false);
    let (version, set_version) = signal(0_u32);
    schedule_incognito_cleanup(set_error);

    let reload = Callback::new(move |(): ()| set_version.update(|value| *value += 1));
    let on_error = Callback::new(move |message: String| set_error.set(Some(message)));

    let on_create = move |_| {
        let reload = reload;
        let is_incognito = incognito.get();
        leptos::task::spawn_local(async move {
            match call_create(String::from("New chat"), String::new()).await {
                Ok(created) => {
                    if is_incognito {
                        mark_incognito_session(&created.id);
                    }
                    reload.run(());
                }
                Err(err) => set_error.set(Some(err.to_string())),
            }
        });
    };

    view! {
        <main id="app-shell" data-testid="sessions-page">
            <h1>"Sessions"</h1>
            {move || error.get().map(|message| view! {
                <p role="alert" data-testid="session-action-error">{message}</p>
            })}
            {move || {
                // Touch the version so any mutation re-issues the blocking
                // load. Under SSR a blocking `Await` holds the response until
                // the real store-backed data is present, so the first paint
                // contains the sessions rather than the skeleton.
                let _ = version.get();
                view! {
                    <Suspense fallback=move || view! { <Skeleton viewport_height=720/> }.into_any()>
                    <Await future=call_list() blocking=true let:result>
                        {match result {
                            Err(err) => view! {
                                <p role="alert" data-testid="session-error">{err.to_string()}</p>
                            }.into_any(),
                            Ok(list) => {
                                let shape = shape_sidebar((*list).clone(), None, false);
                                view! {
                                    <div data-testid="session-list">
                                        <label class="flex items-center gap-1">
                                            <input
                                                type="checkbox"
                                                data-testid="session-incognito"
                                                prop:checked=incognito
                                                on:change=move |ev| set_incognito.set(event_target_checked(&ev))
                                            />
                                            "Incognito (not saved after this browser session)"
                                        </label>
                                        <button type="button" data-testid="session-create" on:click=on_create>
                                            "New chat"
                                        </button>
                                        {shape.favourites.into_iter().map(|s| view! {
                                            <SessionRow session=s reload=reload on_error=on_error/>
                                        }).collect_view()}
                                        {shape.folders.into_iter().map(|folder| view! {
                                            <section data-testid="session-folder" data-folder=folder.name.clone()>
                                                <h2>{folder.name.clone()}</h2>
                                                {folder.sessions.into_iter().map(|s| view! {
                                                    <SessionRow session=s reload=reload on_error=on_error/>
                                                }).collect_view()}
                                                {folder.has_more.then(|| view! {
                                                    <span data-testid="folder-more">"More in this folder"</span>
                                                })}
                                            </section>
                                        }).collect_view()}
                                        {shape.unfiled.into_iter().map(|s| view! {
                                            <SessionRow session=s reload=reload on_error=on_error/>
                                        }).collect_view()}
                                        {(shape.hidden_count > 0).then(|| view! {
                                            <span data-testid="session-more">{shape.hidden_count}</span>
                                        })}
                                        // Export needs the transcript sanitiser
                                        // and a download path this slice does
                                        // not own; show it disabled with the
                                        // reason (REWRITE_PLAN.md §9).
                                        <button type="button" disabled data-testid="session-export" title=NOT_BUILT_REASON>
                                            "Export"
                                        </button>
                                    </div>
                                }
                                .into_any()
                            }
                        }}
                    </Await>
                    </Suspense>
                }
                .into_any()
            }}
        </main>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, folder: &str, important: bool, last: f64) -> SessionView {
        SessionView {
            id: id.to_owned(),
            name: format!("Session {id}"),
            folder: folder.to_owned(),
            important,
            archived: false,
            message_count: 0,
            last_activity: last,
            model: String::new(),
        }
    }

    #[test]
    fn sidebar_caps_at_ten_sessions_and_keeps_active_beyond_the_cap() {
        let all: Vec<_> = (0..12)
            .map(|i| session(&format!("s{i}"), "", false, f64::from(i)))
            .collect();
        let shape = shape_sidebar(all, Some("s0"), false);
        let total = shape.favourites.len()
            + shape.unfiled.len()
            + shape
                .folders
                .iter()
                .map(|f| f.sessions.len())
                .sum::<usize>();
        assert_eq!(total, SIDEBAR_MAX_VISIBLE + 1, "active row stays visible");
        assert_eq!(shape.hidden_count, 2);
        assert!(shape.unfiled.iter().any(|s| s.id == "s0"));
    }

    #[test]
    fn folders_cap_at_five_and_report_hidden_members() {
        let all: Vec<_> = (0..7)
            .map(|i| session(&format!("s{i}"), "work", false, f64::from(i)))
            .collect();
        let shape = shape_sidebar(all, None, true);
        assert_eq!(shape.folders.len(), 1);
        let folder = &shape.folders[0];
        assert_eq!(folder.name, "work");
        assert_eq!(folder.sessions.len(), FOLDER_MAX_VISIBLE);
        assert!(folder.has_more, "7 members must report hidden rows");
    }

    #[test]
    fn favourites_are_promoted_above_regular_sessions() {
        let all = vec![
            session("old", "", false, 1.0),
            session("pinned", "", true, 2.0),
        ];
        let shape = shape_sidebar(all, None, false);
        assert_eq!(shape.favourites.len(), 1);
        assert_eq!(shape.favourites[0].id, "pinned");
        assert!(shape.unfiled.iter().all(|s| !s.important));
    }

    #[test]
    fn show_all_lifts_only_the_top_level_cap() {
        let all: Vec<_> = (0..12)
            .map(|i| session(&format!("s{i}"), "", false, f64::from(i)))
            .collect();
        let shape = shape_sidebar(all, None, true);
        assert_eq!(shape.hidden_count, 0);
        assert_eq!(shape.unfiled.len(), SIDEBAR_MAX_VISIBLE + 2);
    }

    #[test]
    fn history_page_size_is_eight_mobile_twenty_four_desktop() {
        assert_eq!(history_page_limit(320), 8);
        assert_eq!(history_page_limit(MOBILE_BREAKPOINT_PX), 8);
        assert_eq!(history_page_limit(MOBILE_BREAKPOINT_PX + 1), 24);
        assert_eq!(history_page_limit(1920), 24);
    }

    #[test]
    fn skeleton_is_between_eight_and_sixteen_bubbles() {
        assert_eq!(skeleton_bubble_count(0), 8);
        assert_eq!(skeleton_bubble_count(86 * 8), 8);
        assert_eq!(skeleton_bubble_count(86 * 12), 12);
        assert_eq!(skeleton_bubble_count(86 * 40), 16);
    }

    #[test]
    fn clip_history_counts_utf16_units_and_groups_the_omitted_count() {
        let long = format!("{}{}{}", "a".repeat(200_000), "b".repeat(19_990), "😀");
        let clipped = clip_history(&long);
        assert!(clipped.contains("59,992 characters omitted"), "{clipped}");
        assert!(
            clipped.contains("😀"),
            "the tail must survive the UTF-16 boundary"
        );
    }

    #[test]
    fn clip_history_preserves_head_and_tail_and_leaves_short_text_alone() {
        let short = "hello";
        assert_eq!(clip_history(short), short);

        let long = "a".repeat(HISTORY_DISPLAY_CHAR_LIMIT + 500);
        let clipped = clip_history(&long);
        assert!(clipped.contains("characters omitted"));
        // The tail is preserved verbatim, so its end equals the source's end.
        assert!(clipped.ends_with(&long[long.len() - HISTORY_DISPLAY_TAIL_CHARS..]));
    }

    /// The skeleton is a loading state, not fake data: it must actually render
    /// the viewport-sized bubble count, or the loading state is a stub.
    #[test]
    fn the_skeleton_renders_the_viewport_sized_bubbles() {
        let owner = Owner::new();
        owner.set();
        let html = view! { <Skeleton viewport_height=86 * 12 /> }.to_html();
        let rendered = html.matches("data-side=").count();
        assert_eq!(
            rendered, 12,
            "the skeleton must render one bubble per row slot"
        );
        assert!(
            html.contains("role=\"status\""),
            "a loader must be announced"
        );
        assert!(!html.contains("style="), "Tailwind classes only under CSP");
    }

    #[test]
    fn incognito_helpers_round_trip_and_fail_closed() {
        assert_eq!(incognito_ids_from_json("not json"), Vec::<String>::new());
        let ids = mark_incognito(Vec::new(), "abc");
        let ids = mark_incognito(ids, "abc");
        assert_eq!(ids, vec![String::from("abc")]);
        assert_eq!(incognito_ids_from_json(&incognito_ids_to_json(&ids)), ids);
        let ids = vec![String::from("abc"), String::from("def")];
        assert_eq!(
            retain_active_incognito(ids, "abc"),
            vec![String::from("abc")]
        );
    }
}
