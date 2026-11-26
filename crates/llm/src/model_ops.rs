//! Pure model-endpoint, capability and probe decisions (Phase 24 §24.5).
//!
//! Ports the decision halves of `routes/model_routes.py` that do not need an
//! HTTP client, a session or a wall clock: endpoint-kind normalisation, the
//! `/model-endpoints/test` and `/default-chat` contracts, the model-picker
//! allow-list, endpoint cleanup of settings, the 30 s provider-list cache,
//! `_limits_from_model`, and the probe SSE event table.
//!
//! Nothing here mounts a route, reads the environment or opens a socket. The
//! caller supplies normalised inputs (including the current time for the TTL)
//! and applies the returned plans; that is what makes each rule testable as a
//! value rather than as a side effect.

use std::{collections::BTreeSet, net::IpAddr, time::Duration};

use serde_json::{Map, Value};

/// `_PROVIDERS_CACHE_TTL` (`model_routes.py:1911`) — 30 seconds.
pub const PROVIDER_CACHE_TTL: Duration = Duration::from_secs(30);

/// Explicit endpoint kinds (`model_routes.py:456`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EndpointKind {
    /// Infer the category from the URL.
    #[default]
    Auto,
    /// A self-hosted server.
    Local,
    /// A hosted API.
    Api,
    /// A keyed OpenAI-compatible proxy.
    Proxy,
}

impl EndpointKind {
    /// The spelling used on the wire and in Python's kind sets.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Local => "local",
            Self::Api => "api",
            Self::Proxy => "proxy",
        }
    }
}

/// Ports `_normalize_endpoint_kind`: an unknown value is `auto`, never an error.
#[must_use]
pub fn normalize_endpoint_kind(value: &str) -> EndpointKind {
    match value.trim().to_ascii_lowercase().as_str() {
        "local" => EndpointKind::Local,
        "api" => EndpointKind::Api,
        "proxy" => EndpointKind::Proxy,
        _ => EndpointKind::Auto,
    }
}

/// Model-refresh modes (`model_routes.py:457`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RefreshMode {
    /// Bounded automatic refresh.
    #[default]
    Auto,
    /// Only refresh when asked.
    Manual,
    /// Never refresh.
    Disabled,
}

impl RefreshMode {
    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Disabled => "disabled",
        }
    }
}

/// Ports `_normalize_refresh_mode` and its Google override
/// (`_normalize_endpoint_refresh_mode`, `model_routes.py:872-876`).
///
/// An unset mode on a proxy defaults to manual cached-first; an unset mode on
/// the native Gemini host also defaults to manual. An explicit `auto` wins in
/// both cases — the override must not silently override an admin's choice.
#[must_use]
pub fn normalize_refresh_mode(value: &str, kind: EndpointKind, base_url: &str) -> RefreshMode {
    let mode = value.trim().to_ascii_lowercase();
    if mode == "manual" {
        return RefreshMode::Manual;
    }
    if mode == "disabled" {
        return RefreshMode::Disabled;
    }
    // Python only returns `auto` early for a non-proxy kind; a proxy that
    // explicitly asks for `auto` still falls through to its manual default.
    if mode == "auto" && kind != EndpointKind::Proxy {
        return RefreshMode::Auto;
    }
    if value.trim().is_empty() && is_google_api_base(base_url) {
        return RefreshMode::Manual;
    }
    if kind == EndpointKind::Proxy {
        return RefreshMode::Manual;
    }
    RefreshMode::Auto
}

/// Whether the URL is Google's native Generative Language API (`model_routes.py:865`).
#[must_use]
pub fn is_google_api_base(base_url: &str) -> bool {
    parse_url(base_url).host == "generativelanguage.googleapis.com"
}

/// The coarse category an endpoint belongs to (`model_routes.py:786`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointCategory {
    /// Loopback, private, or Tailscale-CGNAT address.
    Local,
    /// Anything else.
    Api,
}

impl EndpointCategory {
    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Api => "api",
        }
    }
}

/// The subset of URL parts the endpoint decisions read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UrlParts<'a> {
    host: &'a str,
    port: Option<u16>,
    path: &'a str,
}

/// A deliberately small URL parser: these decisions only need host, port and
/// path, and refusing to guess on a malformed authority is the fail-closed
/// behaviour Python's `urlparse` has here.
fn parse_url(url: &str) -> UrlParts<'_> {
    let Some(rest) = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("https://"))
    else {
        return UrlParts {
            host: "",
            port: None,
            path: "",
        };
    };
    let split = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(split);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(inside) = authority.strip_prefix('[').and_then(|a| a.split_once(']')) {
        let port = inside.1.strip_prefix(':').and_then(|p| p.parse().ok());
        return UrlParts {
            host: inside.0,
            port,
            path,
        };
    }
    match authority.split_once(':') {
        Some((host, port)) => UrlParts {
            host,
            port: port.parse().ok(),
            path,
        },
        None => UrlParts {
            host: authority,
            port: None,
            path,
        },
    }
}

/// Whether a host is an IP literal in a private or Tailscale range.
///
/// Ports `_local_ip_literal`; private-prefix *DNS names* are deliberately not
/// matched — only real IP literals count.
#[must_use]
pub fn is_local_ip_literal(host: &str) -> bool {
    let Ok(IpAddr::V4(ip)) = host.parse::<IpAddr>() else {
        return false;
    };
    let [a, b, _, _] = ip.octets();
    a == 10
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 100 && (64..=127).contains(&b))
}

/// Ports `_classify_endpoint`, including the Tailscale CGNAT range and explicit
/// kind overrides.
#[must_use]
pub fn classify_endpoint(base_url: &str, kind: EndpointKind) -> EndpointCategory {
    match kind {
        EndpointKind::Local => EndpointCategory::Local,
        EndpointKind::Api | EndpointKind::Proxy => EndpointCategory::Api,
        EndpointKind::Auto => {
            let parts = parse_url(base_url);
            let host = parts.host.to_ascii_lowercase();
            if matches!(host.as_str(), "localhost" | "127.0.0.1" | "0.0.0.0" | "::1")
                || is_local_ip_literal(&host)
            {
                EndpointCategory::Local
            } else {
                EndpointCategory::Api
            }
        }
    }
}

/// Whether an endpoint URL is an Ollama server (`model_routes.py:589`).
#[must_use]
pub fn is_ollama_base(base_url: &str) -> bool {
    let parts = parse_url(base_url);
    parts.port == Some(11434) || parts.host.to_ascii_lowercase().contains("ollama")
}

/// Ports `_normalize_base` (`endpoint_resolver.py:225`).
#[must_use]
pub fn normalize_base(base_url: &str) -> String {
    let mut url = base_url.trim().trim_end_matches('/').to_owned();
    for suffix in [
        "/models",
        "/chat/completions",
        "/completions",
        "/v1/messages",
        "/responses",
    ] {
        if let Some(trimmed) = url.strip_suffix(suffix) {
            url = trimmed.trim_end_matches('/').to_owned();
        }
    }
    for suffix in ["/chat", "/tags", "/generate"] {
        let with_api = format!("/api{suffix}");
        if url.ends_with(&with_api) {
            url.truncate(url.len() - suffix.len());
            url = url.trim_end_matches('/').to_owned();
        }
    }
    url
}

/// Ports `build_chat_url` for the shapes the picker and session cleanup use.
///
/// Anthropic gets `/v1/messages`, native Ollama gets `/api/chat`, a pathless
/// `api.openai.com` gets `/v1/chat/completions`, and everything else gets the
/// OpenAI-compatible `/chat/completions` suffix. Query and fragment are dropped
/// because a chat URL must be safe to append a path to.
#[must_use]
pub fn build_chat_url(base_url: &str) -> String {
    let base = normalize_base(base_url);
    let base = base.split(['?', '#']).next().unwrap_or("");
    let parts = parse_url(base);
    let host = parts.host.to_ascii_lowercase();
    let path = parts.path.trim_end_matches('/');
    if host == "anthropic.com" || host.ends_with(".anthropic.com") {
        let root = path.strip_suffix("/v1").unwrap_or(path);
        return append_path(base, root, "/v1/messages");
    }
    if is_ollama_base(base) {
        let root = if path.is_empty() {
            format!("{base}/api")
        } else if ["/api/chat", "/api/tags", "/api/generate"]
            .iter()
            .any(|suffix| path.ends_with(suffix))
        {
            let origin = &base[..base.len() - path.len()];
            format!("{origin}/api")
        } else if path.ends_with("/api") {
            base.to_owned()
        } else if host.ends_with("ollama.com") {
            let scheme_end = base.find("://").map_or(0, |i| i + 3);
            let authority_end = base[scheme_end..]
                .find('/')
                .map_or(base.len(), |i| scheme_end + i);
            format!(
                "{}://{}/api",
                &base[..scheme_end - 3],
                &base[scheme_end..authority_end]
            )
        } else {
            base.to_owned()
        };
        return format!("{root}/chat");
    }
    if host == "api.openai.com" && path.is_empty() {
        return format!("{base}/v1/chat/completions");
    }
    format!("{base}/chat/completions")
}

/// Appends a suffix to a URL whose path may already carry a prefix.
fn append_path(base: &str, path: &str, suffix: &str) -> String {
    let current = path.trim_end_matches('/');
    if current.is_empty() {
        format!("{base}{suffix}")
    } else {
        format!("{base}{current}{suffix}")
    }
}

/// Ports `_parse_positive_int`: trim, parse, reject below the minimum and
/// clamp above the maximum. Python's `int` accepts a leading `+`.
#[must_use]
pub fn parse_positive_int(raw: &str, minimum: u32, maximum: u32) -> Option<u32> {
    let value: i128 = raw.trim().parse().ok()?;
    if value < i128::from(minimum) {
        return None;
    }
    u32::try_from(value.min(i128::from(maximum))).ok()
}

/// Ports `_explicit_model_list_timeout` (`model_routes.py:569`).
#[must_use]
pub fn explicit_model_list_timeout(
    base_url: &str,
    kind: EndpointKind,
    requested: &str,
) -> Duration {
    if let Some(value) = parse_positive_int(requested, 1, 60) {
        return Duration::from_secs(u64::from(value));
    }
    let category = classify_endpoint(base_url, kind);
    if kind == EndpointKind::Api || kind == EndpointKind::Proxy || category == EndpointCategory::Api
    {
        return Duration::from_secs(30);
    }
    if category == EndpointCategory::Local {
        return Duration::from_secs(15);
    }
    if is_ollama_base(base_url) {
        return Duration::from_secs(3);
    }
    Duration::from_secs(2)
}

/// Ports `_parse_model_list`'s JSON/comma/newline coercion (`model_routes.py:529`).
#[must_use]
pub fn parse_model_list(raw: &str) -> Vec<Box<str>> {
    let text = raw.trim();
    if text.is_empty() {
        return Vec::new();
    }
    let parsed = serde_json::from_str::<Value>(text).ok();
    let items: Vec<String> = match parsed {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            })
            .collect(),
        _ => text.split([',', '\n']).map(str::to_owned).collect(),
    };
    dedup_ids(items.into_iter().map(|s| s.trim().to_owned()))
}

/// Ports `_normalize_model_ids` (`model_routes.py:1225`): non-string JSON
/// entries are dropped here, unlike the more permissive `_parse_model_list`.
#[must_use]
pub fn parse_model_ids(raw: &str) -> Vec<Box<str>> {
    let text = raw.trim();
    if text.is_empty() {
        return Vec::new();
    }
    let items: Vec<String> = match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => text.split([',', '\n']).map(str::to_owned).collect(),
    };
    dedup_ids(items.into_iter().map(|s| s.trim().to_owned()))
}

fn dedup_ids(items: impl Iterator<Item = String>) -> Vec<Box<str>> {
    let mut seen = BTreeSet::<String>::new();
    items
        .filter_map(|item| {
            let item = item.trim();
            if item.is_empty() || !seen.insert(item.to_owned()) {
                None
            } else {
                Some(item.into())
            }
        })
        .collect()
}

/// Ports `_merge_model_ids`: concatenate, de-duplicate, preserve first-seen order.
#[must_use]
pub fn merge_model_ids(lists: &[&[Box<str>]]) -> Vec<Box<str>> {
    let mut seen = BTreeSet::<String>::new();
    lists
        .iter()
        .flat_map(|list| list.iter())
        .filter(|id| seen.insert(id.to_string()))
        .cloned()
        .collect()
}

/// The MLX shim hides the broken raw repo id when a working shim is present.
const MLX_SHIM: &str = "/.cache/odysseus/mlx-shims/deepseek-v4";
const MLX_REPO: &str = "mlx-community/deepseek-v4";

/// Ports `visible_models` including `_filter_mlx_deepseek_v4_repo_when_shimmed`.
#[must_use]
pub fn visible_models(cached: &str, hidden: Option<&str>, pinned: Option<&str>) -> Vec<Box<str>> {
    let mut merged = merge_model_ids(&[
        &parse_model_ids(cached),
        &parse_model_ids(pinned.unwrap_or_default()),
    ]);
    let has_shim = merged.iter().any(|id| id.contains(MLX_SHIM));
    if has_shim {
        merged.retain(|id| !id.to_ascii_lowercase().contains(MLX_REPO));
    }
    let Some(hidden) = hidden.filter(|h| !h.trim().is_empty()) else {
        return merged;
    };
    let hidden = parse_model_ids(hidden);
    merged
        .into_iter()
        .filter(|id| !hidden.contains(id))
        .collect()
}

/// Whether `pinned_models` was deliberately written (`model_routes.py:1324`).
///
/// The Python test is on the raw string, so `[]` counts as written: an explicit
/// empty allow-list means "show no models" and must not fall back to the legacy
/// hide-list migration.
#[must_use]
pub fn has_explicit_pinned_models(raw: Option<&str>) -> bool {
    raw.is_some_and(|raw| !raw.trim().is_empty())
}

/// Ports `_picker_requires_pinning`: API providers use an allow-list.
#[must_use]
pub fn picker_requires_pinning(base_url: &str, kind: EndpointKind) -> bool {
    classify_endpoint(base_url, kind) == EndpointCategory::Api
}

/// The picker's two lists: visible models and the pinned allow-list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerModels {
    /// Ids shown in the picker.
    pub visible: Vec<Box<str>>,
    /// Ids deliberately pinned by the admin.
    pub pinned: Vec<Box<str>>,
}

/// Ports `_picker_models_for_endpoint` (`model_routes.py:1351`).
#[must_use]
pub fn picker_models(
    base_url: &str,
    kind: EndpointKind,
    cached: &str,
    hidden: Option<&str>,
    pinned: Option<&str>,
) -> PickerModels {
    let pinned_ids = parse_model_ids(pinned.unwrap_or_default());
    if picker_requires_pinning(base_url, kind) {
        let pinned = if has_explicit_pinned_models(pinned) {
            pinned_ids
        } else {
            visible_models(cached, hidden, None)
        };
        return PickerModels {
            visible: pinned.clone(),
            pinned,
        };
    }
    PickerModels {
        visible: visible_models(cached, hidden, Some(pinned.unwrap_or_default())),
        pinned: pinned_ids,
    }
}

/// The settings fields that point at an endpoint (`model_routes.py:41`).
const ENDPOINT_SETTING_FIELDS: [(&str, &str, &str); 4] = [
    ("default_endpoint_id", "default_model", "Default Model"),
    ("utility_endpoint_id", "utility_model", "Utility Model"),
    ("research_endpoint_id", "research_model", "Deep Research"),
    ("task_endpoint_id", "task_model", "Background Tasks"),
];

/// Fallback chains whose entries carry an `endpoint_id` (`model_routes.py:48`).
const ENDPOINT_FALLBACK_FIELDS: [(&str, &str); 3] = [
    ("foreground_model_fallbacks", "Foreground Model Fallbacks"),
    ("utility_model_fallbacks", "Utility Model Fallbacks"),
    ("vision_model_fallbacks", "Vision Model Fallbacks"),
];

/// Speech providers spelled as `endpoint:<id>` (`model_routes.py:36`).
const SPEECH_SETTINGS: [(&str, &str, &str, &str); 2] = [
    ("tts_provider", "tts_model", "tts-1", "Text to Speech"),
    ("stt_provider", "stt_model", "base", "Speech to Text"),
];

fn entry_matches(value: Option<&Value>, ep_id: &str) -> bool {
    value.and_then(Value::as_str) == Some(ep_id)
}

/// Ports `_endpoint_settings_using_endpoint` in label order.
#[must_use]
pub fn settings_using_endpoint(
    settings: &Map<String, Value>,
    ep_id: &str,
    include_speech: bool,
) -> Vec<&'static str> {
    let mut labels: Vec<&'static str> = ENDPOINT_SETTING_FIELDS
        .iter()
        .filter(|(key, _, _)| entry_matches(settings.get(*key), ep_id))
        .map(|(_, _, label)| *label)
        .collect();
    labels.extend(ENDPOINT_FALLBACK_FIELDS.iter().filter_map(|(key, label)| {
        let chain = settings.get(*key)?.as_array()?;
        chain
            .iter()
            .any(|entry| entry_matches(entry.get("endpoint_id"), ep_id))
            .then_some(*label)
    }));
    if include_speech {
        let reference = format!("endpoint:{ep_id}");
        labels.extend(
            SPEECH_SETTINGS
                .iter()
                .filter(|(key, _, _, _)| entry_matches(settings.get(*key), &reference))
                .map(|(_, _, _, label)| *label),
        );
    }
    labels
}

/// Ports `_clear_endpoint_settings_for_endpoint`, returning the cleared labels.
///
/// `default_model_fallbacks` is intentionally absent from the allowlist: the
/// legacy data stays on disk even though it no longer affects routing.
pub fn clear_settings_for_endpoint(
    settings: &mut Map<String, Value>,
    ep_id: &str,
    include_speech: bool,
) -> Vec<&'static str> {
    let mut cleared = Vec::new();
    for (ep_key, model_key, label) in ENDPOINT_SETTING_FIELDS {
        if entry_matches(settings.get(ep_key), ep_id) {
            settings.insert(ep_key.into(), Value::String(String::new()));
            settings.insert(model_key.into(), Value::String(String::new()));
            cleared.push(label);
        }
    }
    for (key, label) in ENDPOINT_FALLBACK_FIELDS {
        let Some(chain) = settings.get(key).and_then(Value::as_array).cloned() else {
            continue;
        };
        let kept: Vec<Value> = chain
            .into_iter()
            .filter(|entry| !entry_matches(entry.get("endpoint_id"), ep_id))
            .collect();
        if kept.len()
            < settings
                .get(key)
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        {
            settings.insert(key.into(), Value::Array(kept));
            cleared.push(label);
        }
    }
    if include_speech {
        let reference = format!("endpoint:{ep_id}");
        for (provider_key, model_key, default_model, label) in SPEECH_SETTINGS {
            if entry_matches(settings.get(provider_key), &reference) {
                settings.insert(provider_key.into(), Value::from("disabled"));
                settings.insert(model_key.into(), Value::from(default_model));
                cleared.push(label);
            }
        }
    }
    cleared
}

/// Ports `_clear_user_pref_endpoint_refs`: the root namespace and every named
/// user in `_users` are active; legacy `default_model_fallbacks` is untouched.
pub fn clear_user_pref_endpoint_refs(all_prefs: &mut Value, ep_id: &str) -> usize {
    let Some(root) = all_prefs.as_object_mut() else {
        return 0;
    };
    // Take `_users` out so the root map is not borrowed twice.
    let users = root.remove("_users");
    let mut cleared = usize::from(!clear_settings_for_endpoint(root, ep_id, false).is_empty());
    if let Some(mut users) = users {
        if let Some(map) = users.as_object_mut() {
            for prefs in map.values_mut() {
                if let Some(prefs) = prefs.as_object_mut()
                    && !clear_settings_for_endpoint(prefs, ep_id, false).is_empty()
                {
                    cleared += 1;
                }
            }
        }
        root.insert("_users".into(), users);
    }
    cleared
}

/// Ports `_session_uses_endpoint_url` (`model_routes.py:2608`).
#[must_use]
pub fn session_uses_endpoint_url(session_url: &str, base_url: &str) -> bool {
    if session_url.is_empty() || base_url.is_empty() {
        return false;
    }
    let session = session_url.trim_end_matches('/');
    let base = normalize_base(base_url);
    let base = base.trim_end_matches('/');
    let variants = [
        base.to_owned(),
        format!("{base}/chat/completions"),
        build_chat_url(base).trim_end_matches('/').to_owned(),
    ];
    variants.iter().any(|v| v == session) || session.starts_with(&format!("{base}/"))
}

/// One entry in `GET /api/tools` (`model_routes.py:2695`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolToggle {
    /// The tool tag.
    pub id: Box<str>,
    /// Whether the tag is absent from `disabled_tools`.
    pub enabled: bool,
}

/// Ports the sorted, disabled-aware tool list.
#[must_use]
pub fn tool_toggles(tags: &[&str], disabled: &BTreeSet<&str>) -> Vec<ToolToggle> {
    let mut sorted = tags.to_vec();
    sorted.sort_unstable();
    sorted
        .into_iter()
        .map(|tag| ToolToggle {
            id: tag.into(),
            enabled: !disabled.contains(tag),
        })
        .collect()
}

/// The endpoint fields `PATCH /model-endpoints/{id}` may update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointState {
    /// Endpoint id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Model type label.
    pub model_type: String,
    /// Normalised base URL.
    pub base_url: String,
    /// Optional API key.
    pub api_key: Option<String>,
    /// Whether the endpoint is enabled.
    pub is_enabled: bool,
    /// Explicit tool support.
    pub supports_tools: Option<bool>,
    /// Admin-entered allow-list.
    pub pinned_models: Option<String>,
    /// Legacy hide-list.
    pub hidden_models: Option<String>,
    /// Explicit kind.
    pub endpoint_kind: EndpointKind,
    /// Refresh mode.
    pub refresh_mode: RefreshMode,
    /// Refresh interval in seconds.
    pub refresh_interval: Option<u32>,
    /// Refresh timeout in seconds.
    pub refresh_timeout: Option<u32>,
}

/// Ports `PATCH /model-endpoints/{id}` as a pure state transition.
///
/// An empty body toggles `is_enabled`; a field is changed only when present,
/// and blank strings for `name`/`model_type`/`base_url` leave the old value.
pub fn apply_endpoint_patch(endpoint: &mut EndpointState, body: &Map<String, Value>) {
    if body.is_empty() {
        endpoint.is_enabled = !endpoint.is_enabled;
        return;
    }
    if let Some(value) = body.get("supports_tools") {
        endpoint.supports_tools = match value {
            Value::Bool(b) => Some(*b),
            Value::String(s) if s == "true" => Some(true),
            Value::String(s) if s == "false" => Some(false),
            Value::Number(n) if n.as_i64() == Some(1) => Some(true),
            Value::Number(n) if n.as_i64() == Some(0) => Some(false),
            _ => None,
        };
    }
    if let Some(value) = body.get("is_enabled") {
        endpoint.is_enabled = match value {
            Value::String(s) => matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
            other => other.as_bool().unwrap_or(false),
        };
    }
    if let Some(name) = body.get("name").and_then(Value::as_str) {
        let name = name.trim();
        if !name.is_empty() {
            name.clone_into(&mut endpoint.name);
        }
    }
    if let Some(kind) = body.get("model_type").and_then(Value::as_str) {
        let kind = kind.trim();
        if !kind.is_empty() {
            kind.clone_into(&mut endpoint.model_type);
        }
    }
    if let Some(pinned) = body.get("pinned_models") {
        let ids = parse_model_ids(&pinned.to_string());
        if picker_requires_pinning(&endpoint.base_url, endpoint.endpoint_kind) {
            endpoint.pinned_models = Some(ids_to_json(&ids));
            endpoint.hidden_models = None;
        } else {
            endpoint.pinned_models = (!ids.is_empty()).then(|| ids_to_json(&ids));
        }
    }
    if let Some(kind) = body.get("endpoint_kind").and_then(Value::as_str) {
        endpoint.endpoint_kind = normalize_endpoint_kind(kind);
    }
    if let Some(mode) = body.get("model_refresh_mode").and_then(Value::as_str) {
        endpoint.refresh_mode =
            normalize_refresh_mode(mode, endpoint.endpoint_kind, &endpoint.base_url);
    }
    if let Some(interval) = body.get("model_refresh_interval") {
        endpoint.refresh_interval = parse_value_int(interval, 30, 86_400);
    }
    if let Some(timeout) = body.get("model_refresh_timeout") {
        endpoint.refresh_timeout = parse_value_int(timeout, 1, 60);
    }
    if let Some(key) = body.get("api_key").and_then(Value::as_str) {
        endpoint.api_key = (!key.trim().is_empty()).then(|| key.trim().to_owned());
    }
    if let Some(base) = body.get("base_url").and_then(Value::as_str) {
        let new_base = normalize_base(base.trim().trim_end_matches('/'));
        if !new_base.is_empty() {
            endpoint.base_url = new_base;
        }
    }
}

fn ids_to_json(ids: &[Box<str>]) -> String {
    let values: Vec<Value> = ids.iter().map(|id| Value::from(id.as_ref())).collect();
    Value::Array(values).to_string()
}

fn parse_value_int(value: &Value, minimum: u32, maximum: u32) -> Option<u32> {
    match value {
        Value::String(s) => parse_positive_int(s, minimum, maximum),
        Value::Number(n) => n
            .as_i64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n >= minimum)
            .map(|n| n.min(maximum)),
        _ => None,
    }
}

/// One enabled endpoint considered by `GET /api/default-chat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatEndpoint {
    /// Endpoint id.
    pub id: String,
    /// Base URL used to build `endpoint_url`.
    pub base_url: String,
    /// Owning user; `None` is a shared endpoint.
    pub owner: Option<String>,
    /// Whether enabled endpoints were selected.
    pub enabled: bool,
    /// Discovered models.
    pub cached_models: String,
    /// Legacy hide-list.
    pub hidden_models: Option<String>,
    /// Admin allow-list.
    pub pinned_models: Option<String>,
}

/// Inputs to the default-chat decision (all read by the caller).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultChatInput<'a> {
    /// The resolved caller, empty in single-user mode.
    pub user: &'a str,
    /// Whether the caller is an admin (exempt from owner scoping).
    pub is_admin: bool,
    /// Whether global defaults are shared with regular users.
    pub share_defaults: bool,
    /// Per-user endpoint id.
    pub user_endpoint_id: &'a str,
    /// Per-user model.
    pub user_model: &'a str,
    /// Global endpoint id.
    pub global_endpoint_id: &'a str,
    /// Global model.
    pub global_model: &'a str,
}

/// The response body of `GET /api/default-chat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultChatDecision {
    /// Endpoint id, empty when nothing was found.
    pub endpoint_id: String,
    /// Chat URL, empty when nothing was found.
    pub endpoint_url: String,
    /// Model, empty when the endpoint did not supply one.
    pub model: String,
}

/// Ports `get_default_chat` (`model_routes.py:2413`).
///
/// A regular user's per-user default never falls back to the global admin pick
/// unless `share_defaults_with_users` is set. Owner scoping excludes shared
/// endpoints for regular users both on an explicit pick and on the last-resort
/// "first enabled endpoint" lookup.
#[must_use]
pub fn resolve_default_chat(
    input: DefaultChatInput<'_>,
    endpoints: &[ChatEndpoint],
) -> DefaultChatDecision {
    let user = input.user.trim();
    let scoped = !user.is_empty() && !input.is_admin;
    let (wanted_id, mut model) = if scoped {
        let mut id = input.user_endpoint_id.trim().to_owned();
        let mut model = input.user_model.trim().to_owned();
        if input.share_defaults {
            if id.is_empty() {
                input.global_endpoint_id.trim().clone_into(&mut id);
            }
            if model.is_empty() {
                input.global_model.trim().clone_into(&mut model);
            }
        }
        (id, model)
    } else {
        (
            input.global_endpoint_id.trim().to_owned(),
            input.global_model.trim().to_owned(),
        )
    };

    let owned_by_caller =
        |endpoint: &ChatEndpoint| !scoped || endpoint.owner.as_deref() == Some(user);
    let mut chosen = endpoints.iter().find(|endpoint| {
        endpoint.enabled
            && !wanted_id.is_empty()
            && endpoint.id == wanted_id
            && owned_by_caller(endpoint)
    });
    if chosen.is_none() {
        chosen = endpoints
            .iter()
            .find(|endpoint| endpoint.enabled && owned_by_caller(endpoint));
    }
    let Some(endpoint) = chosen else {
        return DefaultChatDecision {
            endpoint_id: String::new(),
            endpoint_url: String::new(),
            model: String::new(),
        };
    };
    if model.is_empty() {
        let visible = visible_models(
            &endpoint.cached_models,
            endpoint.hidden_models.as_deref(),
            endpoint.pinned_models.as_deref(),
        );
        if let Some(first) = visible.first() {
            model = first.to_string();
        }
    }
    DefaultChatDecision {
        endpoint_id: endpoint.id.clone(),
        endpoint_url: build_chat_url(&endpoint.base_url),
        model,
    }
}

/// Whether two strings are equal after trimming, as Python's form fields do.
#[must_use]
pub fn truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes" | "on"
    )
}

/// The status of a `/model-endpoints/test` ping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingDecision {
    /// Whether any response was received.
    pub reachable: bool,
    /// Whether the server is still warming up (503).
    pub loading: bool,
    /// The ping error, when one was reported.
    pub error: Option<&'static str>,
}

/// Ports `_explicit_model_list_timeout` plus the `min(probe, 10)` ping cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointTestPlan {
    /// Normalised base URL.
    pub base_url: String,
    /// Effective endpoint kind.
    pub kind: EndpointKind,
    /// Category derived from the URL and kind.
    pub category: EndpointCategory,
    /// Model-list timeout.
    pub list_timeout: Duration,
    /// Ping timeout.
    pub ping_timeout: Duration,
}

/// Pure pre-validation for `POST /api/model-endpoints/test`.
#[must_use]
pub fn endpoint_test_plan(
    base_url: &str,
    kind: &str,
    requested_timeout: &str,
) -> Option<EndpointTestPlan> {
    let base_url = normalize_base(base_url);
    if base_url.is_empty() {
        return None;
    }
    let kind = normalize_endpoint_kind(kind);
    let list_timeout = explicit_model_list_timeout(&base_url, kind, requested_timeout);
    Some(EndpointTestPlan {
        list_timeout,
        category: classify_endpoint(&base_url, kind),
        base_url,
        kind,
        ping_timeout: list_timeout.min(Duration::from_secs(10)),
    })
}

/// The response body of `POST /api/model-endpoints/test`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointTestResult {
    /// Whether models were found or the ping reached the server.
    pub online: bool,
    /// The status label.
    pub status: &'static str,
    /// The ping error, if any.
    pub ping_error: Option<&'static str>,
    /// Number of discovered models.
    pub count: usize,
}

/// Ports the status ladder in `test_model_endpoint`: models → `online`, then
/// `loading` → `empty` → `offline`.
#[must_use]
pub fn endpoint_test_result(models: &[Box<str>], ping: Option<PingDecision>) -> EndpointTestResult {
    let reachable = ping.is_some_and(|p| p.reachable);
    EndpointTestResult {
        online: !models.is_empty() || reachable,
        status: if !models.is_empty() {
            "online"
        } else if ping.is_some_and(|p| p.loading) {
            "loading"
        } else if reachable {
            "empty"
        } else {
            "offline"
        },
        ping_error: ping.and_then(|p| p.error),
        count: models.len(),
    }
}

/// The provider-cache verdict (`model_routes.py:1910-1924`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCacheDecision {
    /// Return the cached document.
    ServeCached,
    /// Run discovery and refresh the slot.
    Load,
}

/// The 30 s TTL freshness test, with time supplied by the caller.
///
/// The boundary is strict: an entry is stale at exactly 30 s, matching the
/// Python `(now - time) < 30` condition. A refresh always loads.
#[must_use]
pub fn provider_cache_decision(
    refresh: bool,
    cached_at_secs: Option<u64>,
    now_secs: u64,
) -> ProviderCacheDecision {
    if !refresh
        && cached_at_secs
            .is_some_and(|at| now_secs.saturating_sub(at) < PROVIDER_CACHE_TTL.as_secs())
    {
        return ProviderCacheDecision::ServeCached;
    }
    ProviderCacheDecision::Load
}

/// Positive integer limit from an API payload, as Python's `int_limit` does.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Python int(float) truncates toward zero; the value is checked positive and clamped first"
)]
fn int_limit(value: Option<&Value>) -> Option<u32> {
    let value = value?;
    let parsed = match value {
        Value::Number(n) if n.is_f64() => {
            let n = n.as_f64()?;
            if !n.is_finite() || n <= 0.0 {
                return None;
            }
            return Some((n as u64).min(u64::from(u32::MAX)) as u32);
        }
        Value::Number(n) => n.as_i64()?,
        Value::String(s) => s.trim().parse::<i64>().ok()?,
        Value::Bool(true) => 1,
        _ => return None,
    };
    if parsed <= 0 {
        return None;
    }
    u32::try_from(parsed.min(i64::from(u32::MAX))).ok()
}

fn as_mapping(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// Context and output limits read from a provider's model record.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelLimits {
    /// `context_tokens`: the usable context length.
    pub context_tokens: Option<u32>,
    /// `max_context_tokens` when the server reports a larger maximum.
    pub max_context_tokens: Option<u32>,
    /// Input-token limit (`input_tokens`).
    pub input_tokens: Option<u32>,
    /// Output-token limit (`output_tokens`).
    pub output_tokens: Option<u32>,
    /// llama.cpp training context (`training_context_tokens`).
    pub training_context_tokens: Option<u32>,
    /// llama.cpp parameter count (`parameters`).
    pub parameters: Option<u32>,
    /// llama.cpp model size (`model_bytes`).
    pub model_bytes: Option<u32>,
    /// llama.cpp slot count (`parallel_slots`).
    pub parallel_slots: Option<u32>,
    /// `OpenRouter` per-request limits, in key order.
    pub per_request: Vec<(Box<str>, u32)>,
}

impl ModelLimits {
    /// Fills only the fields the reader actually reported; `None` never
    /// overwrites a value another reader has already set.
    fn merge(&mut self, other: Self) {
        macro_rules! fill {
            ($($field:ident),* $(,)?) => {
                $(if self.$field.is_none() {
                    self.$field = other.$field;
                })*
            };
        }
        fill!(
            context_tokens,
            max_context_tokens,
            input_tokens,
            output_tokens,
            training_context_tokens,
            parameters,
            model_bytes,
            parallel_slots,
        );
        for (key, value) in other.per_request {
            if !self.per_request.iter().any(|(k, _)| k == &key) {
                self.per_request.push((key, value));
            }
        }
    }
}

/// Which reader knows a payload's shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitReader {
    /// LM Studio native model record.
    LmStudio,
    /// `OpenRouter` catalog entry.
    OpenRouter,
    /// llama.cpp `/props` payload.
    LlamaCppProps,
    /// Nothing recognised.
    Unknown,
}

impl LimitReader {
    /// Chooses by payload shape, not by URL — the caller supplies the record
    /// it already fetched.
    #[must_use]
    pub fn for_payload(raw: &Value) -> Self {
        if raw.get("loaded_instances").is_some()
            || raw.get("loaded_context_length").is_some()
            || raw.get("arch").is_some()
        {
            return Self::LmStudio;
        }
        if raw.get("top_provider").is_some() || raw.get("per_request_limits").is_some() {
            return Self::OpenRouter;
        }
        if raw.get("default_generation_settings").is_some() {
            return Self::LlamaCppProps;
        }
        Self::Unknown
    }
}

/// Ports `lmstudio._limits_from_model` (`model_capability_readers/lmstudio.py:41`).
#[must_use]
pub fn limits_from_lmstudio(raw: &Value) -> ModelLimits {
    let mut contexts = Vec::new();
    if let Some(instances) = raw.get("loaded_instances").and_then(Value::as_array) {
        for instance in instances {
            let config = as_mapping(instance.get("config"));
            let value = int_limit(instance.get("context_length"))
                .or_else(|| config.and_then(|c| int_limit(c.get("context_length"))));
            if let Some(value) = value {
                contexts.push(value);
            }
        }
    }
    let loaded =
        int_limit(raw.get("loaded_context_length")).or_else(|| contexts.iter().copied().min());
    let configured =
        int_limit(raw.get("context_length")).or_else(|| int_limit(raw.get("contextLength")));
    let max =
        int_limit(raw.get("max_context_length")).or_else(|| int_limit(raw.get("maxContextLength")));
    let context = loaded.or(configured).or(max);
    ModelLimits {
        context_tokens: context,
        max_context_tokens: max.filter(|max| Some(*max) != context),
        ..ModelLimits::default()
    }
}

/// Ports `openrouter._limits_from_model` (`model_capability_readers/openrouter.py:58`).
#[must_use]
pub fn limits_from_openrouter(raw: &Value) -> ModelLimits {
    let architecture = as_mapping(raw.get("architecture"));
    let top_provider = as_mapping(raw.get("top_provider"));
    let mut limits = ModelLimits::default();
    for (key, canonical) in [
        ("context_length", 0),
        ("max_context_length", 0),
        ("input_token_limit", 1),
        ("output_token_limit", 2),
        ("max_completion_tokens", 2),
    ] {
        let value = int_limit(raw.get(key))
            .or_else(|| architecture.and_then(|m| int_limit(m.get(key))))
            .or_else(|| top_provider.and_then(|m| int_limit(m.get(key))));
        if let Some(value) = value {
            match canonical {
                0 => limits.context_tokens = Some(value),
                1 => limits.input_tokens = Some(value),
                _ => limits.output_tokens = Some(value),
            }
        }
    }
    for (key, value) in as_mapping(raw.get("per_request_limits"))
        .into_iter()
        .flatten()
    {
        if let Some(limit) = int_limit(Some(value)) {
            limits.per_request.push((key.as_str().into(), limit));
        }
    }
    limits
}

/// Ports `llamacpp._limits_from_props` (`model_capability_readers/llamacpp.py:118`).
#[must_use]
pub fn limits_from_llamacpp_props(raw: &Value, slots: Option<&Value>) -> ModelLimits {
    let default_settings = as_mapping(raw.get("default_generation_settings"));
    let n_ctx = default_settings.and_then(|s| int_limit(s.get("n_ctx")));
    let n_ctx = n_ctx.or_else(|| {
        let slots = slots?.as_array()?;
        let contexts: Vec<u32> = slots
            .iter()
            .filter_map(|slot| as_mapping(Some(slot)).and_then(|s| int_limit(s.get("n_ctx"))))
            .collect();
        contexts.iter().copied().min()
    });
    let total_slots = int_limit(raw.get("total_slots"));
    let parallel_slots = total_slots.or_else(|| {
        let slots = slots?.as_array()?;
        u32::try_from(slots.len()).ok().filter(|len| *len > 0)
    });
    let mut limits = ModelLimits {
        context_tokens: n_ctx,
        parallel_slots,
        ..ModelLimits::default()
    };
    let meta = as_mapping(raw.get("meta"));
    limits.training_context_tokens = int_limit(raw.get("n_ctx_train"))
        .or_else(|| meta.and_then(|m| int_limit(m.get("n_ctx_train"))));
    limits.parameters =
        int_limit(raw.get("n_params")).or_else(|| meta.and_then(|m| int_limit(m.get("n_params"))));
    limits.model_bytes =
        int_limit(raw.get("size")).or_else(|| meta.and_then(|m| int_limit(m.get("size"))));
    limits
}

/// Derives limits using the reader that matches the payload.
#[must_use]
pub fn limits_from_model(raw: &Value) -> ModelLimits {
    match LimitReader::for_payload(raw) {
        LimitReader::LmStudio => limits_from_lmstudio(raw),
        LimitReader::OpenRouter => limits_from_openrouter(raw),
        LimitReader::LlamaCppProps => limits_from_llamacpp_props(raw, raw.get("slots")),
        LimitReader::Unknown => {
            // One record can still carry fields from more than one reader —
            // e.g. LM Studio's `data[]` entries have no shape marker at all.
            // Merge them so `context_tokens` is not silently lost.
            let mut limits = ModelLimits::default();
            limits.merge(limits_from_lmstudio(raw));
            limits.merge(limits_from_openrouter(raw));
            limits.merge(limits_from_llamacpp_props(raw, raw.get("slots")));
            limits
        }
    }
}

/// Ports the non-chat model prefixes (`model_routes.py:599-624`).
const NON_CHAT_PREFIXES: &[&str] = &[
    "dall-e",
    "tts-",
    "whisper",
    "text-embedding",
    "embedding",
    "davinci",
    "babbage",
    "moderation",
    "omni-moderation",
    "sora",
    "gpt-image",
    "chatgpt-image",
    "snowflake/arctic-embed",
    "nvidia/nv-embed",
    "embed",
];
const NON_CHAT_EXACT_PREFIXES: &[&str] = &["gpt-audio", "gpt-3.5-turbo-instruct"];
const NON_CHAT_CONTAINS: &[&str] = &[
    "-realtime",
    "-transcribe",
    "-tts",
    "-codex",
    "codex-",
    "content-safety",
    "-safety",
    "-reward",
    "nvclip",
    "kosmos",
    "fuyu",
    "deplot",
    "vila",
    "neva",
    "gliner",
    "riva",
    "-parse",
    "-embedqa",
    "-nemoretriever",
    "topic-control",
    "calibration",
    "ai-synthetic-video",
    "cosmos-reason2",
    "bge",
    "llama-guard",
];

/// Ports `_is_chat_model` (`model_routes.py:621`); non-string ids from an
/// upstream are treated as chat-capable rather than crashing.
#[must_use]
pub fn is_chat_model(model_id: &str) -> bool {
    let mid = model_id.to_ascii_lowercase();
    !NON_CHAT_PREFIXES
        .iter()
        .chain(NON_CHAT_EXACT_PREFIXES)
        .any(|p| mid.starts_with(p))
        && !NON_CHAT_CONTAINS.iter().any(|p| mid.contains(p))
}

/// The outcome of probing one chat model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeStatus {
    /// A completion succeeded.
    Ok,
    /// A non-success response or exception.
    Fail,
    /// The request timed out.
    Timeout,
    /// A discovery-only provider was skipped.
    Skipped,
}

impl ProbeStatus {
    /// The JSON status string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Fail => "fail",
            Self::Timeout => "timeout",
            Self::Skipped => "skipped",
        }
    }

    /// Whether this outcome counts toward `ok`.
    #[must_use]
    pub const fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }

    /// Whether this outcome goes into `hidden_models`.
    #[must_use]
    pub const fn is_failed(self) -> bool {
        matches!(self, Self::Fail | Self::Timeout)
    }
}

/// The probe result fields the emitter copies into a `probe_result` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOutcome {
    /// Status of the tiny completion.
    pub status: ProbeStatus,
    /// Measured latency in milliseconds.
    pub latency_ms: Option<u64>,
    /// A short, already-redacted error string.
    pub error: Option<String>,
    /// Whether this provider only supports discovery.
    pub skipped: bool,
}

impl ProbeOutcome {
    /// A successful probe.
    #[must_use]
    pub const fn ok(latency_ms: u64) -> Self {
        Self {
            status: ProbeStatus::Ok,
            latency_ms: Some(latency_ms),
            error: None,
            skipped: false,
        }
    }

    /// A failed probe with an error string.
    #[must_use]
    pub fn fail(error: &str) -> Self {
        Self {
            status: ProbeStatus::Fail,
            latency_ms: None,
            error: Some(error.to_owned()),
            skipped: false,
        }
    }

    /// A timed-out probe (`latency_ms = timeout * 1000` in Python).
    #[must_use]
    pub fn timeout(timeout_secs: u64) -> Self {
        Self {
            status: ProbeStatus::Timeout,
            latency_ms: Some(timeout_secs * 1000),
            error: Some(format!("Timed out ({timeout_secs}s)")),
            skipped: false,
        }
    }
}

/// One endpoint's contribution to a probe stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget<'a> {
    /// Display name from the endpoint row.
    pub name: &'a str,
    /// Number of models found by discovery, including non-chat ones.
    pub discovered: usize,
    /// Chat-capable models, in discovery order, with their probe outcome.
    pub models: Vec<(String, ProbeOutcome)>,
}

/// The SSE frames emitted by the two probe endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeEvent {
    /// `probe_start`.
    Start {
        /// Endpoint display name.
        endpoint: String,
        /// Number of chat models about to be probed.
        model_count: usize,
        /// Number of non-chat models skipped.
        skipped: usize,
        /// Set only when discovery returned nothing.
        error: Option<String>,
    },
    /// `probe_result`.
    Result {
        /// Endpoint display name.
        endpoint: String,
        /// Model id.
        model: String,
        /// Probe outcome.
        outcome: ProbeOutcome,
    },
    /// `probe_done`.
    Done {
        /// Total models counted (all discovered on the single-endpoint route).
        total: usize,
        /// Successful probes.
        ok: usize,
        /// Failed probes; omitted on `/api/probe`.
        hidden: Option<usize>,
    },
}

impl ProbeEvent {
    /// The event's `type` value.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Start { .. } => "probe_start",
            Self::Result { .. } => "probe_result",
            Self::Done { .. } => "probe_done",
        }
    }

    /// Renders the exact `data: {json}\n\n` frame.
    #[must_use]
    pub fn sse_frame(&self) -> String {
        let json = match self {
            Self::Start {
                endpoint,
                model_count,
                skipped,
                error,
            } => {
                let mut value = serde_json::json!({
                    "type": "probe_start",
                    "endpoint": endpoint,
                    "model_count": model_count,
                });
                match error {
                    Some(error) => {
                        value["error"] = Value::from(error.as_str());
                    }
                    None => {
                        value["skipped"] = Value::from(*skipped);
                    }
                }
                value
            }
            Self::Result {
                endpoint,
                model,
                outcome,
            } => {
                let mut value = serde_json::json!({
                    "type": "probe_result",
                    "model": model,
                    "endpoint": endpoint,
                    "status": outcome.status.as_str(),
                });
                if let Some(latency) = outcome.latency_ms {
                    value["latency_ms"] = Value::from(latency);
                }
                if let Some(error) = &outcome.error {
                    value["error"] = Value::from(error.as_str());
                }
                if outcome.skipped {
                    value["skipped"] = Value::Bool(true);
                }
                value
            }
            Self::Done { total, ok, hidden } => {
                let mut value = serde_json::json!({
                    "type": "probe_done",
                    "total": total,
                    "ok": ok,
                });
                if let Some(hidden) = hidden {
                    value["hidden"] = Value::from(*hidden);
                }
                value
            }
        };
        format!("data: {json}\n\n")
    }
}

fn start_for(target: &ProbeTarget<'_>) -> ProbeEvent {
    if target.discovered == 0 {
        return ProbeEvent::Start {
            endpoint: target.name.to_owned(),
            model_count: 0,
            skipped: 0,
            error: Some("No models found or endpoint offline".to_owned()),
        };
    }
    ProbeEvent::Start {
        endpoint: target.name.to_owned(),
        model_count: target.models.len(),
        skipped: target.discovered.saturating_sub(target.models.len()),
        error: None,
    }
}

fn results_for<'a>(target: &'a ProbeTarget<'a>) -> impl Iterator<Item = ProbeEvent> + 'a {
    target
        .models
        .iter()
        .map(|(model, outcome)| ProbeEvent::Result {
            endpoint: target.name.to_owned(),
            model: model.clone(),
            outcome: outcome.clone(),
        })
}

/// Ports the `GET /api/probe` stream: one start + results per endpoint,
/// then a single done whose `total` counts probed chat models.
#[must_use]
pub fn probe_all_events(targets: &[ProbeTarget<'_>]) -> Vec<ProbeEvent> {
    let mut events = Vec::new();
    let mut total = 0;
    let mut ok = 0;
    for target in targets {
        events.push(start_for(target));
        if target.discovered == 0 {
            continue;
        }
        total += target.models.len();
        ok += target
            .models
            .iter()
            .filter(|(_, outcome)| outcome.status.is_ok())
            .count();
        events.extend(results_for(target));
    }
    events.push(ProbeEvent::Done {
        total,
        ok,
        hidden: None,
    });
    events
}

/// Ports the `GET /api/model-endpoints/{id}/probe` stream: its `done.total`
/// counts *all* discovered models and it reports the hidden count.
#[must_use]
pub fn probe_endpoint_event(target: &ProbeTarget<'_>) -> Vec<ProbeEvent> {
    let mut events = vec![start_for(target)];
    events.extend(results_for(target));
    let ok = target
        .models
        .iter()
        .filter(|(_, outcome)| outcome.status.is_ok())
        .count();
    let hidden = target
        .models
        .iter()
        .filter(|(_, outcome)| outcome.status.is_failed())
        .count();
    events.push(ProbeEvent::Done {
        total: target.discovered,
        ok,
        hidden: Some(hidden),
    });
    events
}

/// The empty `/api/probe` sequence: a single done frame with no `hidden`.
#[must_use]
pub const fn empty_probe_events() -> [ProbeEvent; 1] {
    [ProbeEvent::Done {
        total: 0,
        ok: 0,
        hidden: None,
    }]
}

/// A row selected for probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeEndpoint<'a> {
    /// Endpoint id.
    pub id: &'a str,
    /// Display name.
    pub name: &'a str,
    /// Whether the endpoint is enabled (the query filters on this).
    pub enabled: bool,
}

/// Endpoint validation shared by both probe routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeRequestDecision {
    /// No endpoint rows: emit the empty done frame.
    Empty,
    /// Probe one selected row by index.
    Selected(usize),
    /// An explicit id matched no enabled row (404 at the route layer).
    NotFound,
}

/// Resolves an optional `?endpoint_id=` against the enabled rows.
#[must_use]
pub fn probe_request_decision(
    requested: Option<&str>,
    endpoints: &[ProbeEndpoint<'_>],
) -> ProbeRequestDecision {
    let enabled: Vec<(usize, &ProbeEndpoint<'_>)> = endpoints
        .iter()
        .enumerate()
        .filter(|(_, endpoint)| endpoint.enabled)
        .collect();
    match requested {
        Some(id) => enabled
            .iter()
            .find(|(_, endpoint)| endpoint.id == id)
            .map_or(ProbeRequestDecision::NotFound, |(index, _)| {
                ProbeRequestDecision::Selected(*index)
            }),
        None if enabled.is_empty() => ProbeRequestDecision::Empty,
        None => ProbeRequestDecision::Selected(enabled[0].0),
    }
}
