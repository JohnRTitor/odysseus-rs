//! T0433/A1 — the `/login` page.
//!
//! The Python source is `static/login.html:320-616`. It is a plain HTML form
//! whose inline script fetches `/api/auth/status`, chooses a mode, and then
//! posts to `/api/auth/setup` or `/api/auth/login`. This module ports that
//! behaviour with Leptos components; all decisions stay in `shell_ui.rs` so the
//! component is a thin wiring layer (AGENTS.md §8: no business logic in a
//! component).
//!
//! The auth **API** is real — setup, login, logout, status and policy are ported
//! in `odysseus-web`. Self-service sign-up is deliberately not offered here:
//! `crates/web/src/routes/auth.rs` has no `POST /api/auth/signup`, so rendering
//! a working-looking sign-up form would violate N2. The row is rendered
//! disabled with that reason when the server reports sign-up enabled.
//!
//! The canvas background and the full `visualViewport` resize listener from the
//! Python remain unported; a focus-time padding adjustment does the useful part
//! of the latter. See INCOMPLETE.md A1.

use {
    crate::shell_ui::{
        AuthStatus, LAST_USER_KEY, LoginBootstrap, LoginMode, LoginPolicy, LoginValidation,
        PrefetchPayloads, RememberUser, SESSION_ACTIVE_KEY, TotpStep, login_bootstrap,
        login_fields, password_visibility, prefetch_handoff, remember_user, totp_step,
        validate_new_account,
    },
    leptos::{prelude::*, task::spawn_local},
    leptos_shadcn_button::{Button, default::BUTTON_CLASS},
    leptos_shadcn_card::{Card, CardContent, CardDescription, CardHeader, CardTitle},
    leptos_shadcn_checkbox::Checkbox,
    leptos_shadcn_input::Input as ShadcnInput,
    leptos_shadcn_label::default::LABEL_CLASS,
    serde_json::{Value, json},
};

/// Message shown when a response cannot be parsed. The Rust API returns
/// `{"error": CODE, "message": str}`; `detail` is accepted for the Python wire
/// shape so a mixed deployment still gives a readable error.
const GENERIC_ERROR: &str = "Login failed";

/// Why the sign-up toggle is inert in the Rust port.
const SIGNUP_DISABLED_REASON: &str = "Self-service sign-up is not implemented in the Rust port yet";

/// The browser half of the page. Under `ssr` no event handler ever fires and no
/// `Effect` runs, so these are never called there — the server only renders the
/// form. Keeping the two implementations behind one module means the component
/// itself has no `cfg` branches.
#[cfg(feature = "hydrate")]
mod client {
    use {
        crate::shell_ui::visual_viewport_shift,
        gloo_net::http::Request,
        serde_json::Value,
        web_sys::{RequestCredentials, wasm_bindgen::JsCast, window},
    };

    pub(super) fn storage_get(local: bool, key: &str) -> Option<String> {
        let storage = if local {
            window()?.local_storage().ok()?
        } else {
            window()?.session_storage().ok()?
        }?;
        storage.get_item(key).ok().flatten()
    }

    pub(super) fn storage_set(local: bool, key: &str, value: &str) {
        let storage = if local {
            window().and_then(|w| w.local_storage().ok()).flatten()
        } else {
            window().and_then(|w| w.session_storage().ok()).flatten()
        };
        if let Some(storage) = storage {
            let _ = storage.set_item(key, value);
        }
    }

    pub(super) fn storage_remove(local: bool, key: &str) {
        let storage = if local {
            window().and_then(|w| w.local_storage().ok()).flatten()
        } else {
            window().and_then(|w| w.session_storage().ok()).flatten()
        };
        if let Some(storage) = storage {
            let _ = storage.remove_item(key);
        }
    }

    pub(super) fn redirect_to_app() {
        if let Some(window) = window() {
            let _ = window.location().replace("/");
        }
    }

    pub(super) fn focus_id(id: &str) {
        if let Some(element) = window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(id))
            && let Some(field) = element.dyn_into::<web_sys::HtmlElement>().ok()
        {
            let _ = field.focus();
        }
    }

    pub(super) async fn get_text(path: &str) -> Option<String> {
        let response = Request::get(path)
            .credentials(RequestCredentials::Include)
            .send()
            .await
            .ok()?;
        if !response.ok() {
            return None;
        }
        response.text().await.ok()
    }

    pub(super) async fn post_json(path: &str, body: &Value) -> Option<(u16, String)> {
        let request = Request::post(path)
            .credentials(RequestCredentials::Include)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .ok()?;
        let response = request.send().await.ok()?;
        let status = response.status();
        Some((status, response.text().await.ok()?))
    }

    /// The focus-time half of `login.html:555-568`: a short viewport means the
    /// keyboard is covering the form, so the body is nudged down. A full
    /// `visualViewport` resize listener is deferred.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "visualViewport height and window.innerHeight are non-negative CSS pixel counts"
    )]
    pub(super) fn on_input_focus() {
        let Some(window) = window() else { return };
        let Some(viewport) = window.visual_viewport() else {
            return;
        };
        let Some(inner_height) = window.inner_height().ok().and_then(|value| value.as_f64()) else {
            return;
        };
        let shift = visual_viewport_shift(viewport.height() as u32, inner_height as u32);
        if let Some(body) = window.document().and_then(|d| d.body()) {
            let _ = body.style().set_property("padding-top", shift.padding_top);
        }
    }
}

#[cfg(not(feature = "hydrate"))]
mod client {
    /// No DOM exists on the server: the form is rendered as HTML and becomes
    /// interactive only after hydration. These bodies are unreachable there.
    pub(super) fn storage_get(_local: bool, _key: &str) -> Option<String> {
        None
    }

    pub(super) fn storage_set(_local: bool, _key: &str, _value: &str) {}

    pub(super) fn storage_remove(_local: bool, _key: &str) {}

    pub(super) fn redirect_to_app() {}

    pub(super) fn focus_id(_id: &str) {}

    pub(super) async fn get_text(_path: &str) -> Option<String> {
        None
    }

    pub(super) async fn post_json(_path: &str, _body: &serde_json::Value) -> Option<(u16, String)> {
        None
    }

    pub(super) fn on_input_focus() {}
}

/// Read the error text from an API response. The Rust error envelope uses
/// `message`; the Python original uses `detail`.
fn error_message(body: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return GENERIC_ERROR.into();
    };
    for key in ["message", "detail"] {
        if let Some(text) = value.get(key).and_then(Value::as_str)
            && !text.is_empty()
        {
            return text.into();
        }
    }
    GENERIC_ERROR.into()
}

/// Turn a validation failure into the user-visible text the Python form shows.
fn validation_message(error: &LoginValidation) -> String {
    match error {
        LoginValidation::PasswordMismatch => String::from("Passwords do not match"),
        LoginValidation::TooShort(minimum) => {
            format!("Password must be at least {minimum} characters")
        }
        LoginValidation::Reserved => String::from("This username is reserved"),
    }
}

/// Parse `GET /api/auth/status` into the pure decision input. A malformed body
/// is treated as "no status": the bootstrap then falls back to login mode,
/// never to setup, exactly as the Python's `catch` does.
fn parse_status(body: &str) -> Option<AuthStatus> {
    let value = serde_json::from_str::<Value>(body).ok()?;
    Some(AuthStatus {
        authenticated: value.get("authenticated")?.as_bool()?,
        configured: value.get("configured")?.as_bool()?,
        signup_enabled: value.get("signup_enabled")?.as_bool()?,
    })
}

/// Parse `GET /api/auth/policy`. The endpoint is gated in the Rust port, so an
/// unauthenticated login page receives 401 and this returns the same `{8, []}`
/// defaults the Python client uses when its policy fetch fails.
fn parse_policy(body: &str) -> LoginPolicy {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return LoginPolicy::default();
    };
    let min_length = value
        .get("password_min_length")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(8);
    let reserved_usernames = value
        .get("reserved_usernames")
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    LoginPolicy {
        min_length,
        reserved_usernames,
    }
}

/// Parse `GET /api/version` into the string the footer decorates.
fn parse_version(body: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(body).ok()?;
    value.get("version")?.as_str().map(str::to_owned)
}

/// What a login POST led to.
enum LoginOutcome {
    /// The session cookie is set; run the prefetch handoff and redirect.
    Done,
    /// The password was accepted but a second factor is required.
    NeedsTotp,
    /// A readable reason to show in the form.
    Failed(String),
}

/// POST `/api/auth/login`, including the TOTP resubmit. The second-factor
/// prompt is a **200** with `ok: false` and `requires_totp: true`, so the
/// decision is made on the body, not on the status.
async fn login_request(
    username: &str,
    password: &str,
    remember: bool,
    totp_code: Option<&str>,
) -> LoginOutcome {
    let mut body = json!({
        "username": username.trim(),
        "password": password,
        "remember": remember,
    });
    if let Some(code) = totp_code {
        body["totp_code"] = json!(code.trim());
    }
    let Some((status, text)) = client::post_json("/api/auth/login", &body).await else {
        return LoginOutcome::Failed(String::from(GENERIC_ERROR));
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return LoginOutcome::Failed(error_message(&text));
    };
    if status == 401 {
        return LoginOutcome::Failed(error_message(&text));
    }
    let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let requires_totp = value
        .get("requires_totp")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !ok && requires_totp {
        return LoginOutcome::NeedsTotp;
    }
    if ok {
        LoginOutcome::Done
    } else {
        LoginOutcome::Failed(error_message(&text))
    }
}

/// The setup/signup rows hide remember-me, but the Python checkbox stays
/// checked there, so their auto-login is persistent.
fn remember_value_or(mode: LoginMode, value: bool) -> bool {
    if matches!(mode, LoginMode::Setup | LoginMode::Signup) {
        true
    } else {
        value
    }
}

/// `finishLogin()` from `login.html:492-508`: remember the user, clear the
/// active-session marker, fire the three prefetches, then `replace('/')`.
/// A failed prefetch contributes no write but never blocks the redirect.
async fn finish_login(username: &str, remember: bool) {
    match remember_user(remember, username) {
        RememberUser::Store(name) => client::storage_set(true, LAST_USER_KEY, &name),
        RememberUser::Forget => client::storage_remove(true, LAST_USER_KEY),
    }

    let payloads = PrefetchPayloads {
        sessions: client::get_text("/api/sessions").await,
        features: client::get_text("/api/auth/features").await,
        settings: client::get_text("/api/auth/settings").await,
    };
    let handoff = prefetch_handoff(payloads);
    for (key, value) in handoff.writes {
        client::storage_set(false, key.storage_key(), &value);
    }
    if handoff.clear_session_active {
        client::storage_remove(false, SESSION_ACTIVE_KEY);
    }
    client::redirect_to_app();
}

/// The login page component.
#[expect(
    clippy::must_use_candidate,
    reason = "`#[component]` expands the function and does not carry a `#[must_use]` placed before it through"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the view! tree declares one form; splitting it would separate markup from its handlers"
)]
#[component]
pub fn LoginPage() -> impl IntoView {
    let mode = RwSignal::new(LoginMode::Login);
    let username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let confirm = RwSignal::new(String::new());
    let remember = RwSignal::new(true);
    let totp = RwSignal::new(String::new());
    let totp_mode = RwSignal::new(false);
    let totp_required = RwSignal::new(false);
    let signup_allowed = RwSignal::new(false);
    let version = RwSignal::new(String::new());
    let error = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let show_password = RwSignal::new(false);
    let policy = RwSignal::new(LoginPolicy::default());

    // `Effect` runs only in the browser under hydrate. The failed-request
    // fallbacks are the Python ones: status failure means plain login, policy
    // failure means the 8-character default with no reserved names.
    Effect::new(move |_| {
        let last_user = client::storage_get(true, LAST_USER_KEY);
        spawn_local(async move {
            let status_text = client::get_text("/api/auth/status").await;
            let version_text = client::get_text("/api/version").await;
            let policy_text = client::get_text("/api/auth/policy").await;
            let status = status_text.as_deref().and_then(parse_status);
            let version_text = version_text.as_deref().and_then(parse_version);
            let last_user = last_user.as_deref().filter(|name| !name.is_empty());
            match login_bootstrap(status, version_text.as_deref(), last_user) {
                LoginBootstrap::RedirectToApp => client::redirect_to_app(),
                LoginBootstrap::Surface(surface) => {
                    mode.set(surface.mode);
                    signup_allowed.set(surface.signup_allowed);
                    version.set(surface.version_label);
                    if let Some(name) = surface.prefill_user {
                        username.set(name);
                        client::focus_id("login-password");
                    }
                }
            }
            if let Some(text) = policy_text.as_deref() {
                policy.set(parse_policy(text));
            }
        });
    });

    let submit = move |()| {
        if busy.get() {
            return;
        }
        let name = username.get();
        let password_value = password.get();
        let confirm_value = confirm.get();
        let remember_value = remember.get();
        let current_mode = mode.get();
        let current_policy = policy.get();
        busy.set(true);
        error.set(String::new());
        spawn_local(async move {
            let outcome = match current_mode {
                LoginMode::Setup | LoginMode::Signup => {
                    if let Err(validation) = validate_new_account(
                        current_mode,
                        &name,
                        &password_value,
                        &confirm_value,
                        &current_policy,
                    ) {
                        LoginOutcome::Failed(validation_message(&validation))
                    } else {
                        let body = json!({
                            "username": name.trim(),
                            "password": password_value,
                        });
                        let path = if current_mode == LoginMode::Setup {
                            "/api/auth/setup"
                        } else {
                            "/api/auth/signup"
                        };
                        match client::post_json(path, &body).await {
                            // The Python auto-logs-in after setup/signup.
                            Some((200, _)) => {
                                login_request(&name, &password_value, true, None).await
                            }
                            Some((_, text)) => LoginOutcome::Failed(error_message(&text)),
                            None => LoginOutcome::Failed(String::from(GENERIC_ERROR)),
                        }
                    }
                }
                LoginMode::Login => {
                    let code = totp.get();
                    match totp_step(totp_required.get(), totp_mode.get(), totp_mode.get(), &code) {
                        TotpStep::NeedCode => {
                            LoginOutcome::Failed(String::from("Enter your 2FA code"))
                        }
                        TotpStep::ShowInput => {
                            totp_mode.set(true);
                            totp_required.set(true);
                            LoginOutcome::NeedsTotp
                        }
                        TotpStep::Verify => {
                            login_request(&name, &password_value, remember_value, Some(&code)).await
                        }
                        TotpStep::Finish => {
                            login_request(&name, &password_value, remember_value, None).await
                        }
                    }
                }
            };
            match outcome {
                LoginOutcome::Done => {
                    finish_login(&name, remember_value_or(current_mode, remember_value)).await;
                }
                LoginOutcome::NeedsTotp => {
                    totp_mode.set(true);
                    totp_required.set(true);
                    error.set(String::from("Two-factor code required"));
                    client::focus_id("totp-input");
                }
                LoginOutcome::Failed(message) => error.set(message),
            }
            busy.set(false);
        });
    };

    let toggle_password = move || {
        let next = password_visibility(!show_password.get());
        show_password.set(next.shown);
    };

    let fields = move || login_fields(mode.get(), signup_allowed.get());
    let password_type = Signal::derive(move || {
        if show_password.get() {
            "text".to_owned()
        } else {
            "password".to_owned()
        }
    });
    let disabled = Signal::derive(move || busy.get());
    let aria_label = move || password_visibility(!show_password.get()).aria_label;

    view! {
        <main id="login-page" data-testid="login-page" class="min-h-screen flex items-center justify-center p-4">
            <Card class="w-full max-w-sm">
                <CardHeader>
                    <CardTitle>"Odysseus"</CardTitle>
                    <CardDescription>{move || fields().note}</CardDescription>
                </CardHeader>
                <CardContent>
                    <form
                        on:submit=move |event| {
                            event.prevent_default();
                            submit(());
                        }
                        on:focusin=move |_| client::on_input_focus()
                    >
                        <div class="space-y-4">
                            <label for="login-username" class=LABEL_CLASS>"Username"</label>
                            <ShadcnInput
                                id="login-username"
                                value=username
                                on_change=Callback::new(move |value: String| username.set(value))
                                placeholder="Enter your username"
                                disabled=disabled
                            />
                            <label for="login-password" class=LABEL_CLASS>"Password"</label>
                            <div class="flex gap-2">
                                <ShadcnInput
                                    id="login-password"
                                    value=password
                                    on_change=Callback::new(move |value: String| password.set(value))
                                    input_type=password_type
                                    placeholder="Enter your password"
                                    disabled=disabled
                                />
                                <button
                                    type="button"
                                    aria-label=aria_label
                                    class=format!("{BUTTON_CLASS} h-10 w-10 border border-input bg-background")
                                    on:click=move |_| toggle_password()
                                >
                                    "👁"
                                </button>
                            </div>
                            <Show when=move || fields().confirm>
                                <label for="login-confirm" class=LABEL_CLASS>"Confirm password"</label>
                                <ShadcnInput
                                    id="login-confirm"
                                    value=confirm
                                    on_change=Callback::new(move |value: String| confirm.set(value))
                                    input_type="password"
                                    placeholder="Confirm your password"
                                    disabled=disabled
                                />
                            </Show>
                            <Show when=move || totp_mode.get()>
                                <label for="totp-input" class=LABEL_CLASS>"Two-factor code"</label>
                                <input
                                    id="totp-input"
                                    type="text"
                                    placeholder="Enter 6-digit code"
                                    autocomplete="one-time-code"
                                    inputmode="numeric"
                                    maxlength="8"
                                    class="flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm"
                                    value=totp
                                    on:input=move |event| totp.set(event_target_value(&event))
                                />
                            </Show>
                            <Show when=move || fields().remember>
                                <label class="flex items-center gap-2 text-sm">
                                    <Checkbox
                                        id="login-remember"
                                        checked=remember
                                        on_change=Callback::new(move |value: bool| remember.set(value))
                                        disabled=disabled
                                    />
                                    "Remember me"
                                </label>
                            </Show>
                            <Show when=move || !error.get().is_empty()>
                                <p data-testid="login-error" class="text-sm text-destructive" role="alert">
                                    {move || error.get()}
                                </p>
                            </Show>
                            <Button
                                on_click=Callback::new(submit)
                                disabled=disabled
                                class="w-full"
                            >
                                {move || fields().submit_text}
                            </Button>
                            <Show when=move || fields().toggle && signup_allowed.get()>
                                <p class="text-sm text-muted-foreground">
                                    {move || fields().toggle_text}
                                    <button type="button" disabled title=SIGNUP_DISABLED_REASON>
                                        {move || fields().toggle_link}
                                    </button>
                                    " — " {SIGNUP_DISABLED_REASON}
                                </p>
                            </Show>
                        </div>
                    </form>
                </CardContent>
            </Card>
            <p data-testid="login-version" class="fixed bottom-2 right-2 text-xs text-muted-foreground">
                {move || version.get()}
            </p>
        </main>
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{
            error_message, parse_policy, parse_status, parse_version, remember_value_or,
            validation_message,
        },
        crate::shell_ui::LoginMode,
    };

    #[test]
    fn rust_error_envelope_is_read_before_the_python_one() {
        assert_eq!(
            error_message(r#"{"error":"bad","message":"Password is wrong"}"#),
            "Password is wrong"
        );
        assert_eq!(
            error_message(r#"{"detail":"Invalid credentials"}"#),
            "Invalid credentials"
        );
        assert_eq!(error_message("not json"), "Login failed");
    }

    #[test]
    fn status_body_drives_the_pure_bootstrap() {
        let status =
            parse_status(r#"{"configured":false,"authenticated":false,"signup_enabled":true}"#)
                .expect("status parses");
        assert!(!status.configured);
        assert!(status.signup_enabled);
        assert!(parse_status("{}").is_none());
    }

    #[test]
    fn policy_falls_back_to_the_python_defaults() {
        let parsed = parse_policy(r#"{"password_min_length":12,"reserved_usernames":["api"]}"#);
        assert_eq!(parsed.min_length, 12);
        assert_eq!(parsed.reserved_usernames, ["api"]);
        assert_eq!(parse_policy("401").min_length, 8);
        assert_eq!(parse_policy("401").reserved_usernames, Vec::<String>::new());
    }

    #[test]
    fn version_label_uses_the_api_version() {
        assert_eq!(
            parse_version(r#"{"version":"1.2.3"}"#).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(parse_version("{}"), None);
    }

    #[test]
    fn setup_autologin_always_remembers() {
        assert!(remember_value_or(LoginMode::Setup, false));
        assert!(!remember_value_or(LoginMode::Login, false));
    }

    #[test]
    fn validation_messages_are_the_python_strings() {
        assert_eq!(
            validation_message(&super::LoginValidation::PasswordMismatch),
            "Passwords do not match"
        );
        assert_eq!(
            validation_message(&super::LoginValidation::TooShort(8)),
            "Password must be at least 8 characters"
        );
        assert_eq!(
            validation_message(&super::LoginValidation::Reserved),
            "This username is reserved"
        );
    }
}
