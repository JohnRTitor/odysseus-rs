//! Provider request bodies, ported from Python's `src/llm_core.py`.
//!
//! Every function here is pure: it takes the caller's intent and returns a
//! [`serde_json::Value`] that is byte-for-byte the body the provider expects.
//! There is no network, no clock and no database, which is what makes the
//! awkward parts of the provider contract testable at all.
//!
//! # The four builders
//!
//! | Builder | Python | Endpoint |
//! |---|---|---|
//! | [`build_anthropic_payload`] | `_build_anthropic_payload` (`llm_core.py:1527`) | `POST {anthropic}/v1/messages` |
//! | [`build_openai_payload`] | the inline dict at `llm_core.py:2024` | `POST {openai}/chat/completions` |
//! | [`build_ollama_payload`] | `_build_ollama_payload` (`llm_core.py:731`) | `POST {ollama}/api/chat` |
//! | [`build_chatgpt_responses_payload`] | `_build_chatgpt_responses_payload` (`llm_core.py:1276`) | `POST {chatgpt}/responses` |
//!
//! # The message shape
//!
//! Odysseus carries one canonical conversation shape everywhere: the OpenAI one —
//! `{"role": ..., "content": ...}` plus the optional `tool_calls` / `tool_call_id`
//! extensions. Each builder translates it into whatever its provider speaks, and
//! the translation is where the provider-specific bugs live:
//!
//! * Anthropic wants `system` as a top-level array of blocks, tool results as
//!   `tool_result` blocks, and tool calls as `tool_use` blocks.
//! * Ollama wants `function.arguments` as a JSON **object**, not the JSON string
//!   the OpenAI shape carries, and it wants multimodal content split into a
//!   `content` string plus a base64 `images` array.
//! * The `ChatGPT` Responses API wants `input` items with `input_text` /
//!   `output_text` blocks and the system prompt hoisted into `instructions`.
//!
//! # The gates
//!
//! A request body is not only the conversation: several fields exist because a
//! provider rejects the request without them, and several are dropped because
//! the provider rejects *them*. The gates are:
//!
//! | Gate | Rule | Python |
//! |---|---|---|
//! | [`anthropic_rejects_temperature`] | no `temperature` for Claude Opus 4.7+ | `_anthropic_rejects_temperature` (`llm_core.py:1404`) |
//! | [`omit_temperature`] | no `temperature` for the reasoning models and Moonshot's Kimi | `_omit_temperature` (`llm_core.py:1392`) |
//! | [`uses_max_completion_tokens`] | `max_completion_tokens` instead of `max_tokens` | `_uses_max_completion_tokens` (`llm_core.py:1354`) |
//! | [`supports_stream_options`] | `stream_options.include_usage`, except at `OpenRouter` and Groq | `llm_core.py:2639` |
//! | [`supports_thinking`] | `think: false` for a thinking model on Ollama's `/v1` surface | `_supports_thinking` (`llm_core.py:1445`) |
//!
//! # Two deliberate differences from the Python
//!
//! * **A missing temperature is an absent field, not `null`.** Python's
//!   `payload["temperature"] = None` serialises to `"temperature": null`, which
//!   is not a value any of these APIs documents. Here [`Option::None`] means
//!   "send no temperature", so the key is left out entirely.
//! * **Malformed tool arguments fall back to `{}` instead of raising.** Python
//!   raises `KeyError` for a tool with no `name`, which surfaces as a 500 in the
//!   middle of a chat. A nameless tool is still sent, with an empty name, and the
//!   provider rejects it — which is the correct place for that verdict.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::cache_affinity::UrlParts;

/// Ollama's fallback context window.
///
/// Ports `model_context.DEFAULT_CONTEXT` (`src/model_context.py:106`). A caller
/// that could not discover a model's real window passes this value, and
/// [`build_ollama_payload`] drops it rather than telling Ollama a window it is
/// guessing at.
pub const DEFAULT_CONTEXT: i64 = 128_000;

/// The `max_tokens` Anthropic requests use when the caller gives none.
const ANTHROPIC_DEFAULT_MAX_TOKENS: i64 = 4096;

/// The `instructions` the `ChatGPT` Responses API gets when there is no system
/// message to hoist.
const DEFAULT_RESPONSES_INSTRUCTIONS: &str = "You are a helpful AI assistant.";

/// Tool names that collide with a harmony (`gpt-oss`) built-in, and the aliases
/// the model expects instead.
///
/// Ports `_HARMONY_TOOL_ALIASES` (`src/llm_core.py:1193`).
const HARMONY_TOOL_ALIASES: &[(&str, &str)] = &[
    ("python", "run_python_code"),
    ("bash", "run_shell_command"),
    ("browser", "web_browser_tool"),
];

/// Builds an Anthropic Messages API request body.
///
/// Ports `_build_anthropic_payload` (`src/llm_core.py:1527`).
///
/// Three things happen here that are not obvious from the name:
///
/// * **The temperature is clamped to `[0.0, 1.0]`.** Anthropic's Messages API
///   answers HTTP 400 for anything above 1.0, and Odysseus's own presets and
///   slider reach 2.0, so the clamp has to live in the Anthropic builder. The
///   OpenAI path keeps its wider range — see [`build_openai_payload`].
/// * **The temperature is dropped entirely for Claude Opus 4.7 and later.**
///   Anthropic removed the sampling parameters in Opus 4.7, so sending
///   `temperature` at all — even `0.0` — is a 400. The gate is version-scoped,
///   not `claude-*`-scoped: Sonnet, Haiku and Opus 4.6 still take it. See
///   [`anthropic_rejects_temperature`].
/// * **The system prompt carries a prompt-cache breakpoint.** The agent loop
///   re-sends the same large system prefix every round, so caching it makes
///   Anthropic re-read it from cache instead of re-billing it. The breakpoint is
///   only placed on a prefix that will be reused: a request that carries tools
///   (agentic, multi-round) or a system prompt longer than 4000 characters.
///   A tiny one-off prompt gets no breakpoint, because the cache *write* premium
///   would not pay for itself.
///
/// `max_tokens` falls back to 4096 when the caller gives nothing or a
/// non-positive value, matching the Python.
#[must_use]
pub fn build_anthropic_payload(
    model: &str,
    messages: &[Value],
    temperature: Option<f64>,
    max_tokens: Option<i64>,
    stream: bool,
    tools: &[Value],
) -> Value {
    let (system_parts, chat_messages) = anthropic_messages(messages);

    let mut payload = Map::new();
    payload.insert("model".to_owned(), Value::String(model.to_owned()));
    payload.insert("messages".to_owned(), Value::Array(chat_messages));
    payload.insert(
        "max_tokens".to_owned(),
        json!(
            max_tokens
                .filter(|limit| *limit > 0)
                .unwrap_or(ANTHROPIC_DEFAULT_MAX_TOKENS)
        ),
    );

    if !anthropic_rejects_temperature(model)
        && let Some(value) = temperature
    {
        payload.insert("temperature".to_owned(), json!(value.clamp(0.0, 1.0)));
    }

    if !system_parts.is_empty() {
        payload.insert(
            "system".to_owned(),
            Value::Array(vec![anthropic_system_block(
                &system_parts,
                !tools.is_empty(),
            )]),
        );
    }

    if stream {
        payload.insert("stream".to_owned(), Value::Bool(true));
    }

    if !tools.is_empty() {
        let anthropic_tools = anthropic_tools(tools);
        if !anthropic_tools.is_empty() {
            payload.insert("tools".to_owned(), Value::Array(anthropic_tools));
        }
    }

    Value::Object(payload)
}

/// Builds the headers for an Anthropic request.
///
/// Ports `_build_anthropic_headers` (`src/llm_core.py:1614`).
///
/// The one behaviour worth naming: a caller's `Authorization: Bearer <token>`
/// header becomes `x-api-key: <token>`. Anthropic authenticates with
/// `x-api-key`, and passing the bearer form through gets a 401. Any other
/// authorization scheme is forwarded unchanged, and the caller's own
/// `Content-Type` overrides the default.
///
/// The `anthropic-version` header is required by the Messages API and has no
/// sensible default beyond the version the API is documented against.
#[must_use]
pub fn build_anthropic_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut built = BTreeMap::new();
    built.insert("Content-Type".to_owned(), "application/json".to_owned());
    built.insert("anthropic-version".to_owned(), "2023-06-01".to_owned());

    for (name, value) in headers {
        if name.eq_ignore_ascii_case("authorization") && value.starts_with("Bearer ") {
            built.insert("x-api-key".to_owned(), value["Bearer ".len()..].to_owned());
        } else {
            built.insert(name.clone(), value.clone());
        }
    }

    built
}

/// Builds an OpenAI-compatible chat-completions request body.
///
/// Ports the inline payload at `src/llm_core.py:2024` and its streaming
/// counterpart at `src/llm_core.py:2631`.
///
/// Four provider-specific rules are applied:
///
/// * **The temperature is dropped for models that reject it.** The OpenAI
///   reasoning models (`o1`, `o3`, `o4`, `gpt-5`) accept only their default
///   temperature and answer HTTP 400 for anything else, including `0.0`; the
///   official Moonshot API fixes the temperature for its Kimi K2.5/K2.6 models
///   the same way. See [`omit_temperature`].
/// * **The output cap is `max_completion_tokens` for some models.** `o1`, `o3`,
///   `o4`, `gpt-4.5` and `gpt-5` reject `max_tokens` outright. See
///   [`uses_max_completion_tokens`].
/// * **A streaming request asks for its usage.** The body carries
///   `stream_options: {"include_usage": true}`, so the provider sends a final
///   usage chunk instead of leaving the token counts to be guessed.
///   `OpenRouter` and Groq are the two exceptions: they answer HTTP 400 for
///   the field, so it is left out for them. See [`supports_stream_options`].
/// * **A thinking model on Ollama's OpenAI-compatible surface is told not to
///   think.** The body carries `think: false`, so the tool call does not
///   disappear inside a `<think>` block. See [`supports_thinking`] and
///   [`is_ollama_openai_compat_url`].
///
/// Unlike the Anthropic builder, the temperature is **not** clamped: OpenAI
/// accepts the wider `0.0 ..= 2.0` range that Odysseus's presets and slider use.
///
/// A non-streaming body carries neither `stream` nor `stream_options`: the
/// Python adds both only in its streaming branch (`src/llm_core.py:2635`),
/// and a provider that sees `stream_options` without `stream` may answer
/// HTTP 400.
#[must_use]
pub fn build_openai_payload(
    provider: &str,
    model: &str,
    messages: &[Value],
    temperature: Option<f64>,
    max_tokens: Option<i64>,
    stream: bool,
    url: &str,
) -> Value {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), Value::String(model.to_owned()));
    payload.insert("messages".to_owned(), Value::Array(messages.to_vec()));

    if !omit_temperature(provider, model)
        && let Some(value) = temperature
    {
        payload.insert("temperature".to_owned(), json!(value));
    }

    if let Some(limit) = max_tokens.filter(|limit| *limit > 0) {
        let key = if uses_max_completion_tokens(model) {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        payload.insert(key.to_owned(), json!(limit));
    }

    if stream {
        payload.insert("stream".to_owned(), Value::Bool(true));
        if supports_stream_options(provider) {
            payload.insert("stream_options".to_owned(), json!({"include_usage": true}));
        }
    }

    if is_ollama_openai_compat_url(url) && supports_thinking(model) {
        payload.insert("think".to_owned(), Value::Bool(false));
    }

    Value::Object(payload)
}

/// Whether a provider accepts the `stream_options` request field.
///
/// Ports the `provider not in {"openrouter", "groq"}` clause of the Python's
/// streaming branch (`src/llm_core.py:2639`).
///
/// The clause is keyed on the *provider*, and the Python's provider is the
/// host of the endpoint URL (`_detect_provider`, `src/llm_core.py:966`): an
/// `OpenRouter` endpoint is an `OpenRouter` endpoint whichever path it is
/// configured under. The caller resolves that host to a provider name and
/// passes it here.
///
/// `OpenRouter` and Groq answer HTTP 400 for `stream_options`, so the field is
/// left out for them — which costs the usage chunk, not the answer.
#[must_use]
pub fn supports_stream_options(provider: &str) -> bool {
    !matches!(provider, "openrouter" | "groq")
}

/// Whether a model supports structured thinking output.
///
/// Ports `_supports_thinking` (`src/llm_core.py:1445`).
///
/// The Python's test is a substring test over the lower-cased model id, and
/// this is the same list in the same order:
/// `qwen3`, `qwq`, `deepseek-r1`, `deepseek-reasoner`, `deepseek-v4`,
/// `minimax`, `m2-reap`, `gemma`, `stepfun`, `step-3`, `step3`, `magistral`,
/// `mistral-small`, `mistral-medium`.
#[must_use]
pub fn supports_thinking(model: &str) -> bool {
    const THINKING_MODEL_PATTERNS: &[&str] = &[
        "qwen3",
        "qwq",
        "deepseek-r1",
        "deepseek-reasoner",
        "deepseek-v4",
        "minimax",
        "m2-reap",
        "gemma",
        "stepfun",
        "step-3",
        "step3",
        "magistral",
        "mistral-small",
        "mistral-medium",
    ];

    if model.is_empty() {
        return false;
    }
    let model = model.to_lowercase();
    THINKING_MODEL_PATTERNS
        .iter()
        .any(|pattern| model.contains(pattern))
}

/// Whether a URL is a local Ollama's OpenAI-compatible `/v1` surface.
///
/// Ports `_is_ollama_openai_compat_url` (`src/llm_core.py:578`).
///
/// The host detection mirrors `_is_ollama_native_url` so the two stay in
/// lockstep: a localhost Ollama on a non-default port (a custom
/// `OLLAMA_HOST`, a reverse proxy, a container port remap) is treated the
/// same way here as it is on the native `/api` path.
///
/// Both halves have to hold: the host must be local — `localhost`,
/// `127.0.0.1`, `0.0.0.0`, `::1`, or Ollama's default port `11434` — and the
/// path must be the `/v1` surface. Ollama's native `/api` surface is a
/// different protocol and does not take `think`.
#[must_use]
pub fn is_ollama_openai_compat_url(url: &str) -> bool {
    let Some(parts) = UrlParts::parse(url) else {
        return false;
    };

    let local_ollama_host = matches!(
        parts.host.as_str(),
        "localhost" | "127.0.0.1" | "0.0.0.0" | "::1"
    ) || parts.port == Some(11434);

    local_ollama_host && (parts.path == "/v1" || parts.path.starts_with("/v1/"))
}

/// Builds a native Ollama `/api/chat` request body.
///
/// Ports `_build_ollama_payload` (`src/llm_core.py:731`).
///
/// The interesting part is the message translation, not the envelope:
///
/// * **`function.arguments` becomes an object.** Odysseus carries assistant tool
///   calls in the OpenAI shape, where `arguments` is a JSON *string*. Native
///   Ollama expects a JSON object and rejects the string form with HTTP 400
///   ("Value looks like object, but can't find closing '}' symbol"), which
///   aborts every follow-up round. Arguments that are not valid JSON fall back
///   to `{}` rather than failing the request.
/// * **Multimodal content is split.** Native Ollama does not accept a list for
///   `content`; it wants a `content` string plus a separate `images` array of
///   raw base64 strings. Without the split the image blocks pass through
///   untouched and the vision-capable model never sees the picture.
/// * **Gemini's `extra_content` is dropped.** A cross-provider fallback can hand
///   Ollama a tool call that still carries Gemini's opaque thought signature;
///   it is meaningless to Ollama and must not leak.
///
/// `num_ctx` sets the input context window. Ollama defaults to 2048 when the
/// option is omitted, so a model with a larger advertised window is silently
/// truncated there. The builder only emits the value when it is trusted: a
/// positive, discovered window that is not the [`DEFAULT_CONTEXT`] fallback.
#[must_use]
pub fn build_ollama_payload(
    model: &str,
    messages: &[Value],
    temperature: Option<f64>,
    max_tokens: Option<i64>,
    stream: bool,
    tools: &[Value],
    num_ctx: Option<i64>,
) -> Value {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), Value::String(model.to_owned()));
    payload.insert(
        "messages".to_owned(),
        Value::Array(ollama_normalize_messages(messages)),
    );
    payload.insert("stream".to_owned(), Value::Bool(stream));

    let mut options = Map::new();
    if let Some(value) = temperature {
        options.insert("temperature".to_owned(), json!(value));
    }
    if let Some(limit) = max_tokens.filter(|limit| *limit > 0) {
        options.insert("num_predict".to_owned(), json!(limit));
    }
    if let Some(context) = num_ctx.filter(|context| *context > 0 && *context != DEFAULT_CONTEXT) {
        options.insert("num_ctx".to_owned(), json!(context));
    }
    if !options.is_empty() {
        payload.insert("options".to_owned(), Value::Object(options));
    }

    if !tools.is_empty() {
        payload.insert(
            "tools".to_owned(),
            Value::Array(alias_harmony_tools(tools, model)),
        );
    }

    Value::Object(payload)
}

/// Builds a `ChatGPT` Subscription (Codex) Responses API request body.
///
/// Ports `_build_chatgpt_responses_payload` (`src/llm_core.py:1276`).
///
/// **There is deliberately no `max_output_tokens` in this payload.** The `ChatGPT`
/// Subscription Codex API does not support the parameter, and passing it
/// returns HTTP 400 "Unsupported parameter: `max_output_tokens`". The Python
/// builder takes a `max_tokens` argument for signature symmetry with the other
/// providers and then drops it on the floor; here the parameter does not exist,
/// so the caller cannot accidentally set it.
///
/// The temperature is dropped for the models that reject it, exactly as on the
/// OpenAI-compatible path — see [`restricts_temperature`].
#[must_use]
pub fn build_chatgpt_responses_payload(
    model: &str,
    messages: &[Value],
    temperature: Option<f64>,
    stream: bool,
) -> Value {
    let conversation: Vec<Value> = messages
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) != Some("system"))
        .cloned()
        .collect();

    let mut payload = Map::new();
    payload.insert("model".to_owned(), Value::String(model.to_owned()));
    payload.insert(
        "instructions".to_owned(),
        Value::String(chatgpt_subscription_instructions(messages)),
    );
    payload.insert(
        "input".to_owned(),
        Value::Array(build_responses_input(&conversation)),
    );
    payload.insert("stream".to_owned(), Value::Bool(stream));
    payload.insert("store".to_owned(), Value::Bool(false));

    if !restricts_temperature(model)
        && let Some(value) = temperature
    {
        payload.insert("temperature".to_owned(), json!(value));
    }

    Value::Object(payload)
}

/// Turns a conversation into the Responses API's `input` items.
///
/// Ports `build_responses_input` (`src/chatgpt_subscription.py:302`).
///
/// A `tool` message becomes a `user` message, and an assistant message's blocks
/// are typed `output_text` while every other role's are typed `input_text`.
#[must_use]
pub fn build_responses_input(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .filter(|role| !role.is_empty())
                .unwrap_or("user");
            let role = if role == "tool" { "user" } else { role };
            let input_type = if role == "assistant" {
                "output_text"
            } else {
                "input_text"
            };
            json!({
                "role": role,
                "content": [{
                    "type": input_type,
                    "text": input_content_as_text(message.get("content")),
                }],
            })
        })
        .collect()
}

/// The `instructions` string for a `ChatGPT` Subscription request.
///
/// Ports `_chatgpt_subscription_instructions` (`src/llm_core.py:1264`).
///
/// Every system message is flattened to text and joined with a blank line. A
/// conversation with no system message gets the generic assistant instruction
/// rather than an empty string, because the Responses API rejects an empty
/// `instructions`.
#[must_use]
pub fn chatgpt_subscription_instructions(messages: &[Value]) -> String {
    let instructions: Vec<String> = messages
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("system"))
        .map(|message| content_as_text(message.get("content")).trim().to_owned())
        .filter(|instruction| !instruction.is_empty())
        .collect();

    if instructions.is_empty() {
        DEFAULT_RESPONSES_INSTRUCTIONS.to_owned()
    } else {
        instructions.join("\n\n")
    }
}

/// Whether a native-Anthropic model rejects the `temperature` field.
///
/// Ports `_anthropic_rejects_temperature` (`src/llm_core.py:1404`).
///
/// Anthropic removed the sampling parameters (`temperature`, `top_p`, `top_k`)
/// starting with Claude Opus 4.7, so sending `temperature` at all — even `0.0`
/// — is an HTTP 400. The gate is version-scoped: Opus 4.6 and below, and every
/// Sonnet and Haiku, still accept it.
///
/// The version is read the way Anthropic's model ids are written:
///
/// * `opus` must start a word, so `octopus-4-8` is not an Opus.
/// * The major version is one or two digits and must not be followed by another
///   digit, so `claude-opus-4-20250514` reads as 4.0 rather than as a giant
///   minor version.
/// * The minor version is optional and a missing one reads as `.0`, so
///   `claude-opus-5` is 5.0 and therefore 4.7-or-later.
#[must_use]
pub fn anthropic_rejects_temperature(model: &str) -> bool {
    let lower = model.to_lowercase();
    let bytes = lower.as_bytes();
    let mut cursor = 0usize;

    while let Some(offset) = lower[cursor..].find("opus") {
        let start = cursor + offset;
        cursor = start + 1;

        // `(?<![a-z])`: "opus" must begin a word.
        if start > 0 && bytes[start - 1].is_ascii_lowercase() {
            continue;
        }

        let mut cursor_after = start + "opus".len();
        if bytes
            .get(cursor_after)
            .is_some_and(|byte| matches!(byte, b'-' | b'_'))
        {
            cursor_after += 1;
        }

        let Some((major, after_major)) = parse_version(bytes, cursor_after) else {
            continue;
        };

        let minor = bytes
            .get(after_major)
            .filter(|byte| matches!(byte, b'-' | b'_' | b'.'))
            .and_then(|_| parse_version(bytes, after_major + 1))
            .map_or(0, |(minor, _)| minor);

        return (major, minor) >= (4, 7);
    }

    false
}

/// Whether a model accepts only its default temperature.
///
/// Ports `_restricts_temperature` (`src/llm_core.py:1370`).
///
/// The OpenAI reasoning models (`o1`, `o3`, `o4`, `gpt-5`) accept only the
/// default temperature of 1 and answer HTTP 400 ("Only the default (1) value is
/// supported") for anything else, including `0.0`. `gpt-4.5` is intentionally
/// absent: it is not a reasoning model and takes a temperature normally.
///
/// `kimi-for-coding` is the fifth entry of the Python's
/// `_FIXED_TEMPERATURE_MODELS` (`src/llm_core.py:1368`) and is listed there
/// for the same reason: the Kimi Code model fixes the temperature, and
/// `tests/test_llm_core_temperature_reasoning.py` pins that its payload omits
/// the field. It is a coding model rather than a reasoning one, which is why
/// it is not in the OpenAI family above.
#[must_use]
pub fn restricts_temperature(model: &str) -> bool {
    const FIXED_TEMPERATURE_MODELS: &[&str] = &["o1", "o3", "o4", "gpt-5", "kimi-for-coding"];

    let model = model.to_lowercase();
    matches_model_prefix(&model, FIXED_TEMPERATURE_MODELS)
}

/// Whether a model needs `max_completion_tokens` instead of `max_tokens`.
///
/// Ports `_uses_max_completion_tokens` (`src/llm_core.py:1354`).
///
/// `o1`, `o3`, `o4`, `gpt-4.5` and `gpt-5` reject the older `max_tokens` field.
#[must_use]
pub fn uses_max_completion_tokens(model: &str) -> bool {
    const MAX_COMPLETION_TOKENS_MODELS: &[&str] = &["o1", "o3", "o4", "gpt-4.5", "gpt-5"];

    let model = model.to_lowercase();
    matches_model_prefix(&model, MAX_COMPLETION_TOKENS_MODELS)
}

/// Whether any `/`-separated segment of `model` starts with one of `prefixes`.
///
/// Ports the `m.startswith(p) or f"/{p}" in m` clause of the Python's
/// `_restricts_temperature` and `_uses_max_completion_tokens`
/// (`src/llm_core.py:1354`).
///
/// The Python's substring test and this one agree: `f"/{p}" in m` holds
/// exactly when some segment after the first starts with `p`, because a
/// prefix never contains a `/`. Comparing segments keeps the gate free of
/// allocations — the `format!` the substring form needs is one heap
/// allocation per prefix per request (`AGENTS.md` §12).
fn matches_model_prefix(model: &str, prefixes: &[&str]) -> bool {
    model
        .split('/')
        .any(|segment| prefixes.iter().any(|prefix| segment.starts_with(prefix)))
}

/// Whether a request must leave the temperature to the provider's default.
///
/// Ports `_omit_temperature` (`src/llm_core.py:1392`).
///
/// That is the case for the models in [`restricts_temperature`], and for the
/// official Moonshot API's Kimi K2.5/K2.6 models, which fix the temperature at
/// 1.0 in thinking mode and 0.6 when thinking is disabled. The Moonshot gate is
/// provider-specific on purpose: a self-hosted Kimi deployment may well accept
/// custom sampling values, and older Moonshot models have different defaults.
#[must_use]
pub fn omit_temperature(provider: &str, model: &str) -> bool {
    restricts_temperature(model) || moonshot_rejects_custom_temperature(provider, model)
}

/// Whether the official Moonshot API fixes the temperature for `model`.
///
/// Ports `_moonshot_rejects_custom_temperature` (`src/llm_core.py:1384`).
///
/// Odysseus does not send Moonshot's `thinking` mode control, so the safe
/// default is to omit the temperature and let Moonshot use its own default
/// thinking mode.
fn moonshot_rejects_custom_temperature(provider: &str, model: &str) -> bool {
    if provider != "moonshot" {
        return false;
    }

    let model_id = model.to_lowercase();
    let model_id = model_id.rsplit('/').next().unwrap_or(model_id.as_str());
    let Some(rest) = model_id
        .strip_prefix("kimi-k2.5")
        .or_else(|| model_id.strip_prefix("kimi-k2.6"))
    else {
        return false;
    };

    rest.is_empty() || rest.starts_with(['-', '_', ':'])
}

/// Splits an OpenAI-style conversation into Anthropic's `system` and `messages`.
///
/// Ports the message loop of `_build_anthropic_payload` (`src/llm_core.py:1530`).
///
/// Returns the system prompt parts (which Anthropic takes out of band) and the
/// chat messages.
fn anthropic_messages(messages: &[Value]) -> (Vec<String>, Vec<Value>) {
    let mut system_parts = Vec::new();
    let mut chat_messages = Vec::new();

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match role {
            "system" => system_parts.push(content_as_text(message.get("content"))),
            "tool" => chat_messages.push(anthropic_tool_result(message)),
            "assistant" if message.get("tool_calls").is_some_and(Value::is_array) => {
                chat_messages.push(anthropic_assistant_tool_calls(message));
            }
            _ => chat_messages.push(json!({
                "role": role,
                "content": convert_openai_content_to_anthropic(message.get("content")),
            })),
        }
    }

    (system_parts, chat_messages)
}

/// The Anthropic `tool_result` block for an OpenAI tool message.
fn anthropic_tool_result(message: &Value) -> Value {
    json!({
        "role": "user",
        "content": [{
            "type": "tool_result",
            "tool_use_id": message.get("tool_call_id").and_then(Value::as_str).unwrap_or_default(),
            "content": message.get("content").cloned().unwrap_or_else(|| json!("")),
        }],
    })
}

/// The Anthropic assistant message for an OpenAI message carrying tool calls.
fn anthropic_assistant_tool_calls(message: &Value) -> Value {
    let mut content = Vec::new();

    if let Some(text) = message.get("content").filter(|text| !is_falsy(text)) {
        content.push(json!({"type": "text", "text": text}));
    }

    if let Some(Value::Array(calls)) = message.get("tool_calls") {
        for call in calls {
            let function = call.get("function");
            content.push(json!({
                "type": "tool_use",
                "id": call.get("id").and_then(Value::as_str).unwrap_or_default(),
                "name": function
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                "input": anthropic_tool_input(function.and_then(|function| function.get("arguments"))),
            }));
        }
    }

    json!({"role": "assistant", "content": content})
}

/// The Anthropic `input` for one tool call's arguments.
///
/// The OpenAI shape carries `arguments` as a JSON string; Anthropic wants an
/// object. A string that is not valid JSON falls back to `{}`.
fn anthropic_tool_input(arguments: Option<&Value>) -> Value {
    let Some(arguments) = arguments.filter(|value| !is_falsy(value)) else {
        return json!({});
    };

    match arguments {
        Value::String(text) => serde_json::from_str::<Value>(text).unwrap_or_else(|_| json!({})),
        other => other.clone(),
    }
}

/// The Anthropic `system` block, with its prompt-cache breakpoint.
///
/// Ports the `system_block` construction of `_build_anthropic_payload`
/// (`src/llm_core.py:1590`).
///
/// The breakpoint is placed when the request carries tools (an agentic,
/// multi-round call, where the prefix is always reused) or when the system
/// prompt is longer than 4000 characters. A short, one-off prompt gets no
/// breakpoint: the cache *write* premium would not pay for itself.
fn anthropic_system_block(system_parts: &[String], has_tools: bool) -> Value {
    let text = system_parts.join("\n\n");
    let mut block = Map::new();
    block.insert("type".to_owned(), json!("text"));
    block.insert("text".to_owned(), Value::String(text.clone()));

    if has_tools || text.chars().count() > 4000 {
        block.insert("cache_control".to_owned(), json!({"type": "ephemeral"}));
    }

    Value::Object(block)
}

/// The Anthropic form of a tool list.
///
/// Ports the tool conversion of `_build_anthropic_payload` (`src/llm_core.py:1597`).
///
/// Only `function` tools are converted; anything else is dropped. The last
/// converted tool carries the prompt-cache breakpoint, because a breakpoint
/// caches everything before it in the request.
fn anthropic_tools(tools: &[Value]) -> Vec<Value> {
    let mut converted = Vec::new();

    for tool in tools {
        if tool.get("type").and_then(Value::as_str) != Some("function") {
            continue;
        }
        let function = tool.get("function");
        converted.push(json!({
            "name": function
                .and_then(|function| function.get("name"))
                .cloned()
                .unwrap_or_else(|| json!("")),
            "description": function
                .and_then(|function| function.get("description"))
                .cloned()
                .unwrap_or_else(|| json!("")),
            "input_schema": function
                .and_then(|function| function.get("parameters"))
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
        }));
    }

    if let Some(Value::Object(last)) = converted.last_mut() {
        last.insert("cache_control".to_owned(), json!({"type": "ephemeral"}));
    }

    converted
}

/// Converts OpenAI multimodal content blocks into Anthropic content blocks.
///
/// Ports `_convert_openai_content_to_anthropic` (`src/llm_core.py:1484`).
///
/// An `image_url` block becomes an Anthropic `image` block: a data URI becomes a
/// `base64` source, and an external URL becomes a `url` source. Text blocks pass
/// through unchanged.
fn convert_openai_content_to_anthropic(content: Option<&Value>) -> Value {
    let Some(Value::Array(blocks)) = content else {
        return content.cloned().unwrap_or(Value::Null);
    };

    let converted: Vec<Value> = blocks.iter().filter_map(anthropic_content_block).collect();

    Value::Array(converted)
}

/// The Anthropic form of one OpenAI content block.
///
/// Returns `None` for a block that cannot be represented: a data URI with no
/// payload behind the comma carries no image, so the Python drops it.
fn anthropic_content_block(block: &Value) -> Option<Value> {
    let Value::Object(_) = block else {
        return Some(block.clone());
    };
    if block.get("type").and_then(Value::as_str) != Some("image_url") {
        return Some(block.clone());
    }

    let url = block
        .get("image_url")
        .and_then(|image| image.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    anthropic_image_block(url)
}

/// The Anthropic `image` block for one image URL.
fn anthropic_image_block(url: &str) -> Option<Value> {
    if !url.starts_with("data:") {
        return Some(json!({
            "type": "image",
            "source": {"type": "url", "url": url},
        }));
    }

    let (header, data) = url.split_once(',')?;
    let media_type = header
        .split(';')
        .next()
        .unwrap_or(header)
        .replace("data:", "");
    Some(json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": media_type,
            "data": data,
        },
    }))
}

/// Converts Odysseus's canonical messages into native Ollama messages.
///
/// Ports `_ollama_normalize_messages` (`src/llm_core.py:635`).
fn ollama_normalize_messages(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let Value::Object(fields) = message else {
                return message.clone();
            };
            let mut normalized = fields.clone();

            if let Some(Value::Array(calls)) = fields.get("tool_calls") {
                let converted: Vec<Value> = calls.iter().map(ollama_normalize_tool_call).collect();
                normalized.insert("tool_calls".to_owned(), Value::Array(converted));
            }

            if let Some(Value::Array(content)) = fields.get("content") {
                let (text, images) = ollama_normalize_content(content, fields.get("images"));
                normalized.insert("content".to_owned(), Value::String(text));
                if !images.is_empty() {
                    normalized.insert("images".to_owned(), Value::Array(images));
                }
            }

            Value::Object(normalized)
        })
        .collect()
}

/// The Ollama form of one tool call.
///
/// Ports the tool-call half of `_ollama_normalize_messages` (`src/llm_core.py:667`).
///
/// The result carries only `function` and `id`: everything else the caller sent
/// — Gemini's opaque `extra_content`, for one — is dropped.
fn ollama_normalize_tool_call(call: &Value) -> Value {
    let function = call.get("function");
    let arguments = ollama_tool_arguments(function.and_then(|function| function.get("arguments")));

    let mut normalized = Map::new();
    normalized.insert(
        "function".to_owned(),
        json!({
            "name": function
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
            "arguments": arguments,
        }),
    );
    if let Some(id) = call.get("id").filter(|id| !is_falsy(id)) {
        normalized.insert("id".to_owned(), id.clone());
    }

    Value::Object(normalized)
}

/// The Ollama `arguments` for one tool call.
///
/// The OpenAI shape carries `arguments` as a JSON string; native Ollama wants an
/// object and rejects the string form with HTTP 400.
fn ollama_tool_arguments(arguments: Option<&Value>) -> Value {
    let parsed = match arguments {
        Some(Value::String(text)) if text.trim().is_empty() => json!({}),
        Some(Value::String(text)) => {
            serde_json::from_str::<Value>(text).unwrap_or_else(|_| json!({}))
        }
        Some(other) => other.clone(),
        None => json!({}),
    };

    if is_falsy(&parsed) { json!({}) } else { parsed }
}

/// The Ollama `content` string and `images` array for a multimodal message.
///
/// Ports the image half of `_ollama_normalize_messages` (`src/llm_core.py:685`).
///
/// Native Ollama's `images` array holds raw base64, so the `data:` prefix is
/// stripped. An `image_url` that is not a data URI is skipped rather than sent:
/// native Ollama does not fetch HTTP URLs, and a string it silently ignores
/// looks like a working request that dropped the picture.
fn ollama_normalize_content(
    content: &[Value],
    existing_images: Option<&Value>,
) -> (String, Vec<Value>) {
    let mut text_parts = Vec::new();
    let mut images: Vec<Value> = existing_images
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for block in content {
        let Value::Object(_) = block else {
            continue;
        };
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").filter(|text| !is_falsy(text)) {
                    text_parts.push(python_str(text));
                }
            }
            Some("image_url") => {
                let Some(url) = block
                    .get("image_url")
                    .and_then(|image| image.get("url"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                if !url.starts_with("data:") {
                    continue;
                }
                if let Some((_, base64)) = url.split_once(',')
                    && !base64.is_empty()
                {
                    images.push(Value::String(base64.to_owned()));
                }
            }
            _ => {}
        }
    }

    (text_parts.join("\n").trim().to_owned(), images)
}

/// Renames the tools that collide with a harmony built-in.
///
/// Ports `_alias_harmony_tools` (`src/llm_core.py:1206`).
///
/// `gpt-oss` models have built-in tools named `python`, `bash` and `browser`;
/// a caller-supplied tool with one of those names would shadow the built-in, so
/// it is renamed on the way out.
///
/// The rename is one-way here. The Python maps the name back when it parses
/// the response (`_unalias_harmony_tool_name`, `src/llm_core.py:1222`), but
/// this crate has no response parser: the alias is what the model's tool call
/// carries, and recognising it is the caller's job.
fn alias_harmony_tools(tools: &[Value], model: &str) -> Vec<Value> {
    if !model.to_lowercase().contains("gpt-oss") {
        return tools.to_vec();
    }

    tools
        .iter()
        .map(|tool| {
            let name = tool
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str);
            let Some(alias) = name.and_then(|name| {
                HARMONY_TOOL_ALIASES
                    .iter()
                    .find(|(original, _)| *original == name)
                    .map(|(_, alias)| *alias)
            }) else {
                return tool.clone();
            };

            let mut aliased = tool.clone();
            if let Some(function) = aliased.get_mut("function").and_then(Value::as_object_mut) {
                function.insert("name".to_owned(), Value::String(alias.to_owned()));
            }
            aliased
        })
        .collect()
}

/// The text of a message's content, for the Responses `instructions` string.
///
/// Ports `_message_content_as_text` (`src/llm_core.py:1245`).
fn content_as_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                Value::Object(_) => part
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.get("content").and_then(Value::as_str))
                    .map(str::to_owned),
                other if !is_falsy(other) => Some(python_str(other)),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => python_str(other),
    }
}

/// The text of a message's content, for a Responses `input` item.
///
/// Ports the content handling of `build_responses_input`
/// (`src/chatgpt_subscription.py:302`).
///
/// The difference from [`content_as_text`] is deliberate and matches the Python:
/// here a part's `text` or `content` is used whichever is truthy, and a
/// non-string value is stringified rather than skipped.
fn input_content_as_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.is_object())
            .map(|part| {
                part.get("text")
                    .filter(|text| !is_falsy(text))
                    .or_else(|| part.get("content").filter(|content| !is_falsy(content)))
                    .map_or_else(String::new, python_str)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => python_str(other),
    }
}

/// A value rendered the way Python's `str()` would render it.
pub(crate) fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

/// Whether a value is falsy in Python's sense.
///
/// Python treats `None`, `False`, zero, the empty string and empty collections
/// as falsy, and the ported helpers rely on that: `fn.get("arguments") or "{}"`
/// must not send `null` where the Python sends `{}`.
pub(crate) fn is_falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(flag) => !*flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value == 0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
    }
}

/// Reads a one- or two-digit version number that is not followed by another digit.
///
/// Ports the `(\d{1,2})(?!\d)` groups of the version pattern in
/// `_anthropic_rejects_temperature` (`src/llm_core.py:1423`).
///
/// The digit cap is what stops a dated model id from being read as a version:
/// `claude-opus-4-20250514` must parse as 4.0, not as 4.20250514.
fn parse_version(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let mut digits = 0usize;
    let mut value = 0u32;
    let mut cursor = start;

    while cursor < bytes.len() && digits < 2 && bytes[cursor].is_ascii_digit() {
        value = value * 10 + u32::from(bytes[cursor] - b'0');
        digits += 1;
        cursor += 1;
    }

    if digits == 0 {
        return None;
    }
    if bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
        return None;
    }

    Some((value, cursor))
}
